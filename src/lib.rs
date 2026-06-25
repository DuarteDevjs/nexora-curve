use anchor_lang::prelude::*;
use anchor_spl::{
    associated_token::AssociatedToken,
    token::{self, Mint, MintTo, Token, TokenAccount, Transfer},
};

declare_id!("65GuDBZQakTkqruP5Fz8M7KFmvpUsg56bLk5FBMht3Nm");

const VIRTUAL_SOL_INIT: u64 = 30_000_000_000; // 30 SOL in lamports
const CURVE_SUPPLY: u64 = 800_000_000_000_000; // 800M tokens (6 decimals)
const GRAD_TARGET: u64 = 85_000_000_000; // 85 SOL
const TRADE_FEE_BPS: u64 = 100; // 1%
// K = virtual_sol * virtual_tokens at launch (scaled as u128)
const K: u128 = (VIRTUAL_SOL_INIT as u128) * (CURVE_SUPPLY as u128);

#[program]
pub mod nexora_curve {
    use super::*;

    // Step 1: create mint + curve PDA + sol vault. Split from init_vault to stay under
    // sBPF 4096-byte stack limit (CPI instruction data accumulates fast with many init accounts).
    pub fn create_token(
        ctx: Context<CreateToken>,
        name: String,
        symbol: String,
        uri: String,
    ) -> Result<()> {
        let bump = ctx.bumps.curve;
        let vault_bump = ctx.bumps.sol_vault;
        let mint_key = ctx.accounts.mint.key();
        let creator_key = ctx.accounts.creator.key();

        let curve = &mut ctx.accounts.curve;
        curve.creator = creator_key;
        curve.mint = mint_key;
        curve.sol_raised = 0;
        curve.virtual_sol = VIRTUAL_SOL_INIT;
        curve.curve_supply_remaining = CURVE_SUPPLY;
        curve.graduated = false;
        curve.name = name;
        curve.symbol = symbol;
        curve.uri = uri;
        curve.bump = bump;
        curve.vault_bump = vault_bump;

        emit!(TokenCreated {
            mint: mint_key,
            creator: creator_key,
            name: curve.name.clone(),
            symbol: curve.symbol.clone(),
        });

        Ok(())
    }

    // Step 2: create the token vault ATA + mint the full curve supply into it.
    pub fn init_vault(ctx: Context<InitVault>) -> Result<()> {
        let mint_key = ctx.accounts.mint.key();
        let bump = ctx.accounts.curve.bump;

        let seeds: &[&[u8]] = &[b"curve", mint_key.as_ref(), &[bump]];
        let signer_seeds = &[seeds];

        token::mint_to(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                MintTo {
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.curve_token_vault.to_account_info(),
                    authority: ctx.accounts.curve.to_account_info(),
                },
                signer_seeds,
            ),
            CURVE_SUPPLY,
        )?;

        Ok(())
    }

    pub fn buy(ctx: Context<DoTrade>, sol_in: u64) -> Result<()> {
        let mint_key = ctx.accounts.mint.key();
        let user_key = ctx.accounts.user.key();

        {
            let curve = &ctx.accounts.curve;
            require!(!curve.graduated, NexoraError::AlreadyGraduated);
            require!(sol_in > 0, NexoraError::ZeroAmount);
        }

        let fee = sol_in.saturating_mul(TRADE_FEE_BPS) / 10_000;
        let sol_net = sol_in - fee;
        let (tokens_out, new_v_sol, bump) = {
            let curve = &ctx.accounts.curve;
            let v_sol = curve.virtual_sol as u128;
            let new_v_sol = v_sol + sol_net as u128;
            let tokens_out = (K / v_sol - K / new_v_sol) as u64;
            require!(tokens_out > 0, NexoraError::ZeroOutput);
            require!(tokens_out <= curve.curve_supply_remaining, NexoraError::ExceedsCurveSupply);
            (tokens_out, new_v_sol as u64, curve.bump)
        };

        // SOL: buyer → sol_vault
        anchor_lang::solana_program::program::invoke(
            &anchor_lang::solana_program::system_instruction::transfer(
                &user_key,
                &ctx.accounts.sol_vault.key(),
                sol_in,
            ),
            &[
                ctx.accounts.user.to_account_info(),
                ctx.accounts.sol_vault.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
            ],
        )?;

        // Tokens: curve_vault → user
        let seeds: &[&[u8]] = &[b"curve", mint_key.as_ref(), &[bump]];
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.curve_token_vault.to_account_info(),
                    to: ctx.accounts.user_token_account.to_account_info(),
                    authority: ctx.accounts.curve.to_account_info(),
                },
                &[seeds],
            ),
            tokens_out,
        )?;

        let curve = &mut ctx.accounts.curve;
        curve.sol_raised = curve.sol_raised.saturating_add(sol_in);
        curve.virtual_sol = new_v_sol;
        curve.curve_supply_remaining -= tokens_out;
        let new_sol_raised = curve.sol_raised;
        let graduated = new_sol_raised >= GRAD_TARGET;
        if graduated {
            curve.graduated = true;
            emit!(CurveGraduated { mint: mint_key, sol_raised: new_sol_raised });
        }

        emit!(TradeEvent {
            mint: mint_key,
            user: user_key,
            side: 0,
            sol_amount: sol_in,
            token_amount: tokens_out,
            new_sol_raised,
        });

        Ok(())
    }

    pub fn sell(ctx: Context<DoTrade>, tokens_in: u64) -> Result<()> {
        let mint_key = ctx.accounts.mint.key();
        let user_key = ctx.accounts.user.key();

        let (sol_out, gross_out, new_v_sol) = {
            let curve = &ctx.accounts.curve;
            require!(!curve.graduated, NexoraError::AlreadyGraduated);
            require!(tokens_in > 0, NexoraError::ZeroAmount);
            let v_sol = curve.virtual_sol as u128;
            let new_v_sol = K / (K / v_sol + tokens_in as u128);
            let gross_out = (v_sol - new_v_sol) as u64;
            let fee = gross_out.saturating_mul(TRADE_FEE_BPS) / 10_000;
            let sol_out = gross_out - fee;
            require!(sol_out > 0, NexoraError::ZeroOutput);
            require!(sol_out <= curve.sol_raised, NexoraError::InsufficientLiquidity);
            (sol_out, gross_out, new_v_sol as u64)
        };

        // Tokens: user → curve_vault
        token::transfer(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.user_token_account.to_account_info(),
                    to: ctx.accounts.curve_token_vault.to_account_info(),
                    authority: ctx.accounts.user.to_account_info(),
                },
            ),
            tokens_in,
        )?;

        // SOL: sol_vault → user
        **ctx.accounts.sol_vault.to_account_info().try_borrow_mut_lamports()? -= sol_out;
        **ctx.accounts.user.to_account_info().try_borrow_mut_lamports()? += sol_out;

        let curve = &mut ctx.accounts.curve;
        curve.sol_raised = curve.sol_raised.saturating_sub(gross_out);
        curve.virtual_sol = new_v_sol;
        curve.curve_supply_remaining += tokens_in;
        let new_sol_raised = curve.sol_raised;

        emit!(TradeEvent {
            mint: mint_key,
            user: user_key,
            side: 1,
            sol_amount: sol_out,
            token_amount: tokens_in,
            new_sol_raised,
        });

        Ok(())
    }
}

// ── Accounts ──────────────────────────────────────────────────────────────

// Step 1: 3 init accounts — stays under sBPF 4096-byte stack limit.
#[derive(Accounts)]
pub struct CreateToken<'info> {
    #[account(mut)]
    pub creator: Signer<'info>,

    #[account(
        init,
        payer = creator,
        mint::decimals = 6,
        mint::authority = curve,
        mint::freeze_authority = curve,
    )]
    pub mint: Box<Account<'info, Mint>>,

    #[account(
        init,
        payer = creator,
        space = CurveState::LEN,
        seeds = [b"curve", mint.key().as_ref()],
        bump,
    )]
    pub curve: Box<Account<'info, CurveState>>,

    /// CHECK: PDA vault that holds bonding curve SOL.
    #[account(
        init,
        payer = creator,
        space = 8,
        seeds = [b"sol_vault", mint.key().as_ref()],
        bump,
    )]
    pub sol_vault: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

// Step 2: create ATA + mint curve supply into it.
#[derive(Accounts)]
pub struct InitVault<'info> {
    #[account(mut)]
    pub creator: Signer<'info>,

    pub mint: Box<Account<'info, Mint>>,

    #[account(
        mut,
        seeds = [b"curve", mint.key().as_ref()],
        bump = curve.bump,
        has_one = mint,
    )]
    pub curve: Box<Account<'info, CurveState>>,

    #[account(
        init,
        payer = creator,
        associated_token::mint = mint,
        associated_token::authority = curve,
    )]
    pub curve_token_vault: Box<Account<'info, TokenAccount>>,

    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct DoTrade<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    pub mint: Box<Account<'info, Mint>>,

    #[account(
        mut,
        seeds = [b"curve", mint.key().as_ref()],
        bump = curve.bump,
        has_one = mint,
    )]
    pub curve: Box<Account<'info, CurveState>>,

    #[account(
        mut,
        associated_token::mint = mint,
        associated_token::authority = curve,
    )]
    pub curve_token_vault: Box<Account<'info, TokenAccount>>,

    #[account(
        init_if_needed,
        payer = user,
        associated_token::mint = mint,
        associated_token::authority = user,
    )]
    pub user_token_account: Box<Account<'info, TokenAccount>>,

    /// CHECK: PDA vault that holds bonding curve SOL.
    #[account(
        mut,
        seeds = [b"sol_vault", mint.key().as_ref()],
        bump = curve.vault_bump,
    )]
    pub sol_vault: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

// ── State ──────────────────────────────────────────────────────────────────

#[account]
pub struct CurveState {
    pub creator: Pubkey,             // 32
    pub mint: Pubkey,                // 32
    pub sol_raised: u64,             // 8
    pub virtual_sol: u64,            // 8
    pub curve_supply_remaining: u64, // 8
    pub graduated: bool,             // 1
    pub bump: u8,                    // 1
    pub vault_bump: u8,              // 1
    pub name: String,                // 4 + 50
    pub symbol: String,              // 4 + 10
    pub uri: String,                 // 4 + 200
}

impl CurveState {
    pub const LEN: usize = 8   // discriminator
        + 32 + 32              // creator, mint
        + 8 + 8 + 8            // sol_raised, virtual_sol, curve_supply_remaining
        + 1 + 1 + 1            // graduated, bump, vault_bump
        + (4 + 50)             // name
        + (4 + 10)             // symbol
        + (4 + 200);           // uri
}

// ── Events ─────────────────────────────────────────────────────────────────

#[event]
pub struct TokenCreated {
    pub mint: Pubkey,
    pub creator: Pubkey,
    pub name: String,
    pub symbol: String,
}

#[event]
pub struct TradeEvent {
    pub mint: Pubkey,
    pub user: Pubkey,
    pub side: u8,
    pub sol_amount: u64,
    pub token_amount: u64,
    pub new_sol_raised: u64,
}

#[event]
pub struct CurveGraduated {
    pub mint: Pubkey,
    pub sol_raised: u64,
}

// ── Errors ─────────────────────────────────────────────────────────────────

#[error_code]
pub enum NexoraError {
    #[msg("Token has already graduated to DEX")]
    AlreadyGraduated,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Calculated output is zero")]
    ZeroOutput,
    #[msg("Exceeds available curve supply")]
    ExceedsCurveSupply,
    #[msg("Insufficient liquidity in vault")]
    InsufficientLiquidity,
}
