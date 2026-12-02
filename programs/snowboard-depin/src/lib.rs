use anchor_lang::prelude::*;
use anchor_spl::token::{self, Burn, Mint, Token, TokenAccount, Transfer};
use solana_program::ed25519_program;
use solana_program::sysvar::instructions as sysvar_instructions;

declare_id!("EniMLABsumavDA61s9y5i4NHi9vGW8749dpedqa5az8m");

const MAX_G_FORCE: u32 = 1500; // 15.00 G
const MAX_TIMESTAMP_DRIFT_SECS: i64 = 120;
const MIN_EVENT_INTERVAL_SECS: i64 = 1;
const ED25519_HEADER_SIZE: usize = 16;

#[program]
pub mod fusion_space {
    use super::*;

    // 1. Регистрация устройства (датчика)
    pub fn register_device(ctx: Context<RegisterDevice>, device_pubkey: Pubkey) -> Result<()> {
        let registry = &mut ctx.accounts.device_registry;
        let now = Clock::get()?.unix_timestamp;

        registry.owner = ctx.accounts.owner.key();
        registry.device_pubkey = device_pubkey;
        registry.is_active = true;
        registry.sequence = 0;
        registry.last_timestamp = now;
        registry.bump = ctx.bumps.device_registry;

        emit!(DeviceRegistered {
            device: device_pubkey,
            owner: registry.owner,
        });
        Ok(())
    }

    // 2. Запись трюка с проверкой Ed25519-подписи, времени и последовательности
    pub fn record_motion(
        ctx: Context<RecordMotion>,
        trick_type: u8,
        g_force: u32,
        timestamp: i64,
        sequence: u64,
    ) -> Result<()> {
        let registry = &mut ctx.accounts.device_registry;
        let event = &mut ctx.accounts.motion_event;
        let now = Clock::get()?.unix_timestamp;

        require!(registry.is_active, CustomError::DeviceInactive);
        require!(
            registry.owner == ctx.accounts.user.key(),
            CustomError::UnauthorizedUser
        );
        require!(sequence == registry.sequence, CustomError::InvalidSequence);
        require!(g_force <= MAX_G_FORCE, CustomError::PhysicsLimitExceeded);

        // Проверка актуальности метки времени и минимального интервала между событиями
        require!(
            (timestamp - now).abs() <= MAX_TIMESTAMP_DRIFT_SECS,
            CustomError::InvalidTimestamp
        );
        if registry.sequence > 0 {
            require!(
                timestamp - registry.last_timestamp >= MIN_EVENT_INTERVAL_SECS,
                CustomError::ActionTooFrequent
            );
        }

        // Формируем подписанное сообщение с привязкой к пользователю и устройству
        let mut message = Vec::with_capacity(32 + 32 + 1 + 4 + 8 + 8);
        message.extend_from_slice(ctx.accounts.user.key().as_ref());
        message.extend_from_slice(registry.device_pubkey.as_ref());
        message.push(trick_type);
        message.extend_from_slice(&g_force.to_le_bytes());
        message.extend_from_slice(&timestamp.to_le_bytes());
        message.extend_from_slice(&sequence.to_le_bytes());

        verify_ed25519_signature(
            &ctx.accounts.instructions_sysvar,
            &registry.device_pubkey,
            &message,
        )?;

        event.device = registry.device_pubkey;
        event.user = ctx.accounts.user.key();
        event.trick_type = trick_type;
        event.g_force = g_force;
        event.timestamp = timestamp;
        event.sequence = sequence;
        event.bump = ctx.bumps.motion_event;

        registry.sequence = registry
            .sequence
            .checked_add(1)
            .ok_or(error!(CustomError::Overflow))?;
        registry.last_timestamp = timestamp;

        emit!(MotionRecorded {
            device: event.device,
            user: event.user,
            trick_type,
            g_force,
            timestamp,
            sequence,
        });
        Ok(())
    }

    // 3. Стейкинг токенов для доступа к B2B-данным
    pub fn stake_for_access(ctx: Context<StakeForAccess>, amount: u64) -> Result<()> {
        require!(amount > 0, CustomError::ZeroAmount);

        let cpi_accounts = Transfer {
            from: ctx.accounts.user_token.to_account_info(),
            to: ctx.accounts.vault.to_account_info(),
            authority: ctx.accounts.user.to_account_info(),
        };
        let cpi_ctx = CpiContext::new(ctx.accounts.token_program.to_account_info(), cpi_accounts);
        token::transfer(cpi_ctx, amount)?;

        emit!(Staked {
            user: ctx.accounts.user.key(),
            amount,
        });
        Ok(())
    }

    // 4. Отдельная функция безвозвратного сжигания токенов
    pub fn burn_tokens(ctx: Context<BurnTokens>, amount: u64) -> Result<()> {
        require!(amount > 0, CustomError::ZeroAmount);

        let cpi_accounts = Burn {
            mint: ctx.accounts.mint.to_account_info(),
            from: ctx.accounts.user_token.to_account_info(),
            authority: ctx.accounts.user.to_account_info(),
        };
        let cpi_ctx = CpiContext::new(ctx.accounts.token_program.to_account_info(), cpi_accounts);
        token::burn(cpi_ctx, amount)?;

        emit!(TokensBurned {
            user: ctx.accounts.user.key(),
            mint: ctx.accounts.mint.key(),
            amount,
        });
        Ok(())
    }
}

// --- ВСПОМОГАТЕЛЬНАЯ ФУНКЦИЯ ДЛЯ ED25519 ---

fn verify_ed25519_signature(
    instructions_sysvar: &UncheckedAccount,
    expected_pubkey: &Pubkey,
    expected_message: &[u8],
) -> Result<()> {
    let instruction = sysvar_instructions::load_instruction_at_checked(
        0,
        &instructions_sysvar.to_account_info(),
    )
    .map_err(|_| error!(CustomError::MissingEd25519Instruction))?;

    require!(
        instruction.program_id == ed25519_program::id(),
        CustomError::InvalidEd25519Instruction
    );

    let data = instruction.data;
    require!(
        data.len() >= ED25519_HEADER_SIZE,
        CustomError::InvalidEd25519Instruction
    );
    require!(data[0] == 1, CustomError::InvalidEd25519Instruction);

    let public_key_offset = u16::from_le_bytes([data[6], data[7]]) as usize;
    let message_data_offset = u16::from_le_bytes([data[10], data[11]]) as usize;
    let message_data_size = u16::from_le_bytes([data[12], data[13]]) as usize;

    let pubkey_end = public_key_offset
        .checked_add(32)
        .ok_or(error!(CustomError::InvalidEd25519Instruction))?;
    let message_end = message_data_offset
        .checked_add(message_data_size)
        .ok_or(error!(CustomError::InvalidEd25519Instruction))?;

    require!(
        pubkey_end <= data.len() && message_end <= data.len(),
        CustomError::InvalidEd25519Instruction
    );

    let pubkey_bytes: [u8; 32] = data[public_key_offset..pubkey_end]
        .try_into()
        .map_err(|_| error!(CustomError::InvalidEd25519Instruction))?;
    require!(
        &pubkey_bytes == expected_pubkey.as_ref(),
        CustomError::InvalidDeviceSignature
    );

    let message = &data[message_data_offset..message_end];
    require!(
        message == expected_message,
        CustomError::InvalidSignedMessage
    );

    Ok(())
}

// --- АККАУНТЫ И СТРУКТУРЫ ---

#[derive(Accounts)]
#[instruction(device_pubkey: Pubkey)]
pub struct RegisterDevice<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(
        init,
        payer = owner,
        space = 8 + DeviceRegistry::INIT_SPACE,
        seeds = [b"device", device_pubkey.as_ref()],
        bump
    )]
    pub device_registry: Account<'info, DeviceRegistry>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct RecordMotion<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    /// CHECK: Системный аккаунт инструкций Solana, проверяется по константе адреса.
    #[account(address = sysvar_instructions::ID)]
    pub instructions_sysvar: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [b"device", device_registry.device_pubkey.as_ref()],
        bump = device_registry.bump
    )]
    pub device_registry: Account<'info, DeviceRegistry>,

    #[account(
        init,
        payer = user,
        space = 8 + MotionEvent::INIT_SPACE,
        seeds = [
            b"motion",
            device_registry.device_pubkey.as_ref(),
            &device_registry.sequence.to_le_bytes()
        ],
        bump
    )]
    pub motion_event: Account<'info, MotionEvent>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct StakeForAccess<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    #[account(mut)]
    pub user_token: Account<'info, TokenAccount>,

    #[account(mut)]
    pub vault: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct BurnTokens<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    #[account(mut)]
    pub mint: Account<'info, Mint>,

    #[account(
        mut,
        constraint = user_token.owner == user.key(),
        constraint = user_token.mint == mint.key()
    )]
    pub user_token: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

#[account]
pub struct DeviceRegistry {
    pub owner: Pubkey,
    pub device_pubkey: Pubkey,
    pub is_active: bool,
    pub sequence: u64,
    pub last_timestamp: i64,
    pub bump: u8,
}

impl DeviceRegistry {
    pub const INIT_SPACE: usize = 32 + 32 + 1 + 8 + 8 + 1;
}

#[account]
pub struct MotionEvent {
    pub device: Pubkey,
    pub user: Pubkey,
    pub trick_type: u8,
    pub g_force: u32,
    pub timestamp: i64,
    pub sequence: u64,
    pub bump: u8,
}

impl MotionEvent {
    pub const INIT_SPACE: usize = 32 + 32 + 1 + 4 + 8 + 8 + 1;
}

// --- СОБЫТИЯ И ОШИБКИ ---

#[event]
pub struct DeviceRegistered {
    pub device: Pubkey,
    pub owner: Pubkey,
}

#[event]
pub struct MotionRecorded {
    pub device: Pubkey,
    pub user: Pubkey,
    pub trick_type: u8,
    pub g_force: u32,
    pub timestamp: i64,
    pub sequence: u64,
}

#[event]
pub struct Staked {
    pub user: Pubkey,
    pub amount: u64,
}

#[event]
pub struct TokensBurned {
    pub user: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
}

#[error_code]
pub enum CustomError {
    #[msg("Device is inactive")]
    DeviceInactive,
    #[msg("Unauthorized user")]
    UnauthorizedUser,
    #[msg("Invalid sequence")]
    InvalidSequence,
    #[msg("Physics limit exceeded")]
    PhysicsLimitExceeded,
    #[msg("Invalid or out-of-sync timestamp")]
    InvalidTimestamp,
    #[msg("Actions are performed too frequently")]
    ActionTooFrequent,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Overflow")]
    Overflow,
    #[msg("Missing Ed25519 instruction")]
    MissingEd25519Instruction,
    #[msg("Invalid Ed25519 instruction")]
    InvalidEd25519Instruction,
    #[msg("Invalid device signature")]
    InvalidDeviceSignature,
    #[msg("Invalid signed message")]
    InvalidSignedMessage,
}
