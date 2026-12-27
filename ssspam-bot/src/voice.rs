use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::Context as _;
use dashmap::DashMap;
use serenity::{
    async_trait,
    client::Context as SerenityContext,
    model::id::{ChannelId, GuildId},
};
use songbird::{
    Call, CoreEvent, Event, EventContext, EventHandler as VoiceEventHandler, Songbird,
    error::JoinError,
    events::context_data::{DisconnectKind, DisconnectReason},
    model::CloseCode as VoiceCloseCode,
};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::ChannelManager;

#[derive(Default)]
struct GuildVoiceState {
    /// Incremented on every join/rejoin/leave so a stale `DriverDisconnect` event from an earlier
    /// connection or channel (including one fired while an explicit `join` is in flight) cannot
    /// tear down a newer connection.
    generation: u64,
    /// The bot left by itself to join anew, and has not succeeded yet, or has failed and left again.
    /// Wherever Discord has it then, it still belongs in the bound channel, unlike after a moderator
    /// moved or disconnected it.
    rejoining: bool,
}

/// Serializes voice join/leave/reconnect operations per guild so concurrent `~join`, `~leave`,
/// `cache_ready`, `leave_voice_channel`, and `DriverDisconnect` handlers do not race.
static VOICE_STATES: LazyLock<DashMap<GuildId, Arc<Mutex<GuildVoiceState>>>> =
    LazyLock::new(DashMap::new);

const LEAVE_WAIT_TIMEOUT: Duration = Duration::from_millis(1500);
const LEAVE_POLL_INTERVAL: Duration = Duration::from_millis(25);

fn guild_voice_state(guild_id: GuildId) -> Arc<Mutex<GuildVoiceState>> {
    Arc::clone(
        VOICE_STATES
            .entry(guild_id)
            .or_insert_with(|| Arc::new(Mutex::new(GuildVoiceState::default())))
            .value(),
    )
}

fn bot_voice_channel(ctx: &SerenityContext, guild_id: GuildId) -> Option<ChannelId> {
    let bot_id = ctx.cache.current_user().id;
    ctx.cache.guild(guild_id).and_then(|guild| {
        guild
            .voice_states
            .get(&bot_id)
            .and_then(|voice_state| voice_state.channel_id)
    })
}

fn is_channel_bots_only(
    ctx: &SerenityContext,
    guild_id: GuildId,
    voice_channel_id: ChannelId,
) -> anyhow::Result<bool> {
    let Some(guild) = ctx.cache.guild(guild_id).map(|g| g.clone()) else {
        return Ok(false);
    };
    let channel = guild
        .channels
        .get(&voice_channel_id)
        .context("Failed to get GuildChannel")?;
    let members = channel.members(&ctx.cache)?;
    Ok(members.iter().all(|m| m.user.bot))
}

const fn is_retryable_join_error(err: &JoinError) -> bool {
    matches!(
        err,
        JoinError::Driver(_) | JoinError::TimedOut | JoinError::Dropped
    )
}

/// Returns whether a failed `manager.join(guild_id, target_vc)` should be retried after removing
/// the existing `Call`. When the bot is still connected to a *different* voice channel in Discord's
/// cache (for example, `~join` from a full or inaccessible channel while live elsewhere), removing
/// the `Call` would disconnect the live channel unnecessarily.
fn should_retry_join_after_reset(
    err: &JoinError,
    current_bot_vc: Option<ChannelId>,
    target_vc: ChannelId,
) -> bool {
    is_retryable_join_error(err) && current_bot_vc.is_none_or(|vc| vc == target_vc)
}

const fn should_reconnect_after_disconnect(
    _kind: DisconnectKind,
    reason: Option<DisconnectReason>,
) -> bool {
    // Include DisconnectKind::Connect because Songbird also emits it when a mid-session gateway
    // VOICE_SERVER_UPDATE/VOICE_STATE_UPDATE triggers raw_connect on an existing Call and exhausts
    // retries (with no caller awaiting manager.join). Disconnect events fired during an explicit
    // join are filtered out by the per-guild generation counter.
    !matches!(
        reason,
        None | Some(
            DisconnectReason::Requested
                | DisconnectReason::AttemptDiscarded
                | DisconnectReason::WsClosed(Some(
                    VoiceCloseCode::Disconnected
                        | VoiceCloseCode::RateLimited
                        | VoiceCloseCode::CallTerminated,
                )),
        )
    )
}

async fn remove_call_and_wait_leave(ctx: &SerenityContext, manager: &Songbird, guild_id: GuildId) {
    let was_in_voice = bot_voice_channel(ctx, guild_id).is_some();
    match manager.remove(guild_id).await {
        Ok(()) | Err(JoinError::NoCall) => {}
        Err(e) => warn!(?guild_id, "Failed to remove stale voice call: {e:?}"),
    }
    if !was_in_voice {
        return;
    }
    // Wait for Discord's VOICE_STATE_UPDATE(channel_id: None) to reach the cache before sending a
    // fresh join; otherwise Songbird's Call::update_state_inner would treat the delayed None as a
    // kick and abort the new join with JoinError::Dropped.
    let deadline = tokio::time::Instant::now() + LEAVE_WAIT_TIMEOUT;
    while bot_voice_channel(ctx, guild_id).is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(LEAVE_POLL_INTERVAL).await;
    }
}

async fn register_disconnect_handler(
    call: &Arc<Mutex<Call>>,
    ctx: SerenityContext,
    guild_id: GuildId,
    generation: u64,
) {
    let mut handler = call.lock().await;
    handler.remove_all_global_events();
    handler.add_global_event(
        Event::Core(CoreEvent::DriverDisconnect),
        VoiceDisconnectHandler {
            ctx,
            guild_id,
            generation,
        },
    );
}

async fn join_with_retry(
    ctx: &SerenityContext,
    state: &mut GuildVoiceState,
    manager: &Songbird,
    guild_id: GuildId,
    voice_channel_id: ChannelId,
    force_reset: bool,
) -> anyhow::Result<()> {
    // Advance the generation before touching Songbird so any DriverDisconnect emitted from the
    // previous connection (including during a channel move on a reused Call or a failed first join
    // attempt) is ignored once this operation releases the lock.
    state.generation = state.generation.wrapping_add(1);
    let generation = state.generation;

    let had_call = manager.get(guild_id).is_some();
    // If Songbird still holds a Call while Discord's cache says we are not in voice (for example
    // after a Gateway shard reconnect), its stored voice session is stale and manager.join() for
    // the same channel would skip the gateway and fail with close code 4006.
    if had_call && (force_reset || bot_voice_channel(ctx, guild_id).is_none()) {
        info!(
            ?guild_id,
            ?voice_channel_id,
            force_reset,
            "Resetting stale voice call before joining"
        );
        state.rejoining = true;
        remove_call_and_wait_leave(ctx, manager, guild_id).await;
    }

    let joined = match manager.join(guild_id, voice_channel_id).await {
        Err(e)
            if should_retry_join_after_reset(
                &e,
                bot_voice_channel(ctx, guild_id),
                voice_channel_id,
            ) =>
        {
            warn!(
                ?guild_id,
                ?voice_channel_id,
                "Failed to join voice channel ({e:?}); resetting call and retrying once"
            );
            state.rejoining = true;
            remove_call_and_wait_leave(ctx, manager, guild_id).await;
            let retried = manager.join(guild_id, voice_channel_id).await;
            if let Err(e) = &retried
                && should_retry_join_after_reset(
                    e,
                    bot_voice_channel(ctx, guild_id),
                    voice_channel_id,
                )
            {
                // Discord may have the bot in the channel all the same, where it would stay
                // without a voice connection.
                remove_call_and_wait_leave(ctx, manager, guild_id).await;
            }
            retried
        }
        joined => joined,
    };
    let call = match joined {
        Ok(call) => call,
        Err(e) => {
            let at = bot_voice_channel(ctx, guild_id);
            if at.is_some_and(|at| at != voice_channel_id) {
                // It never left the other channel, or a moderator moved it there meanwhile.
                state.rejoining = false;
            }
            // If we failed to move while still connected to another channel, keep disconnect
            // recovery active on the surviving Call under the new generation.
            if at.is_some()
                && let Some(existing_call) = manager.get(guild_id)
            {
                register_disconnect_handler(&existing_call, ctx.clone(), guild_id, generation)
                    .await;
            }
            return Err(e.into());
        }
    };

    state.rejoining = false;
    register_disconnect_handler(&call, ctx.clone(), guild_id, generation).await;
    Ok(())
}

async fn leave_locked(
    ctx: &SerenityContext,
    state: &mut GuildVoiceState,
    channel_manager: &ChannelManager,
    guild_id: GuildId,
) -> anyhow::Result<()> {
    state.generation = state.generation.wrapping_add(1);
    state.rejoining = false;
    channel_manager.leave(&guild_id);

    let manager = songbird::get(ctx)
        .await
        .context("Songbird Voice client placed in at initialization.")?
        .clone();
    match manager.remove(guild_id).await {
        Ok(()) | Err(JoinError::NoCall) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Joins `voice_channel_id` in `guild_id` and records its `(voice_channel_id, text_channel_id)`
/// binding in `ChannelManager` under the same per-guild lock.
pub async fn join_and_bind_voice_channel(
    ctx: &SerenityContext,
    guild_id: GuildId,
    voice_channel_id: ChannelId,
    text_channel_id: ChannelId,
) -> anyhow::Result<()> {
    let lock = guild_voice_state(guild_id);
    let mut state = lock.lock().await;

    let manager = songbird::get(ctx)
        .await
        .context("Songbird Voice client placed in at initialization.")?
        .clone();

    join_with_retry(ctx, &mut state, &manager, guild_id, voice_channel_id, false).await?;

    let channel_manager = ctx
        .data
        .read()
        .await
        .get::<ChannelManager>()
        .context("Could not get ChannelManager")?
        .clone();
    channel_manager.join(guild_id, voice_channel_id, text_channel_id);
    Ok(())
}

/// Rejoins whichever voice channel `ChannelManager` currently binds for `guild_id` (checked inside
/// the per-guild lock so a concurrent `~leave` cannot be undone).
pub async fn rejoin_bound_voice_channel(
    ctx: &SerenityContext,
    guild_id: GuildId,
) -> anyhow::Result<()> {
    let lock = guild_voice_state(guild_id);
    let mut state = lock.lock().await;

    let channel_manager = ctx
        .data
        .read()
        .await
        .get::<ChannelManager>()
        .context("Could not get ChannelManager")?
        .clone();
    let Some(voice_channel_id) = channel_manager.get_voice_channel_id(&guild_id) else {
        return Ok(());
    };

    let manager = songbird::get(ctx)
        .await
        .context("Songbird Voice client placed in at initialization.")?
        .clone();

    join_with_retry(ctx, &mut state, &manager, guild_id, voice_channel_id, false).await
}

/// Leaves the voice channel for `guild_id` and clears its `ChannelManager` binding.
pub async fn leave_guild_voice(ctx: &SerenityContext, guild_id: GuildId) -> anyhow::Result<()> {
    let lock = guild_voice_state(guild_id);
    let mut state = lock.lock().await;

    let channel_manager = ctx
        .data
        .read()
        .await
        .get::<ChannelManager>()
        .context("Could not get ChannelManager")?
        .clone();
    leave_locked(ctx, &mut state, &channel_manager, guild_id).await
}

/// The voice channel, if any, that a user is no longer in, by their voice states before and after.
/// Muting and the like change the state too.
pub fn channel_left(old: Option<ChannelId>, new: Option<ChannelId>) -> Option<ChannelId> {
    old.filter(|_| old != new)
}

/// Leaves the voice channel for `guild_id` if only bots remain in the currently bound channel,
/// checking binding and membership under the per-guild lock so concurrent `~join` moves cannot be
/// missed or undone.
///
/// If someone's leaving a channel is the reason to look, `left` is that channel, and nothing is done
/// unless it is the bound one. The bot's own voice state is never a reason: a moderator may have moved the bot to an empty channel, where it
/// waits for people.
pub async fn leave_voice_channel_if_empty(
    ctx: &SerenityContext,
    guild_id: GuildId,
    left: Option<ChannelId>,
) -> anyhow::Result<()> {
    let lock = guild_voice_state(guild_id);
    let mut state = lock.lock().await;

    let channel_manager = ctx
        .data
        .read()
        .await
        .get::<ChannelManager>()
        .context("Could not get ChannelManager")?
        .clone();
    let Some(current_vc) = channel_manager.get_voice_channel_id(&guild_id) else {
        return Ok(());
    };
    if left.is_some_and(|left| left != current_vc)
        || !is_channel_bots_only(ctx, guild_id, current_vc)?
    {
        return Ok(());
    }

    leave_locked(ctx, &mut state, &channel_manager, guild_id).await
}

/// Where Discord has the bot, compared with the voice channel that `ChannelManager` binds.
#[derive(Debug, PartialEq, Eq)]
enum Placement {
    AsBound,
    /// A moderator moved the bot.
    Moved(ChannelId),
    /// A moderator disconnected the bot, or its channel was deleted.
    Out,
}

fn placement(bound: Option<ChannelId>, at: Option<ChannelId>, rejoining: bool) -> Placement {
    if rejoining {
        return Placement::AsBound;
    }
    match (bound, at) {
        (Some(_), None) => Placement::Out,
        (Some(bound), Some(at)) if bound != at => Placement::Moved(at),
        _ => Placement::AsBound,
    }
}

/// Makes the binding follow the bot after its own voice state changed.
///
/// `told` is the channel in the event. Disconnected by a moderator, the bot forgets the channel, or it
/// would come back after a restart.
pub async fn follow_own_voice_state(
    ctx: &SerenityContext,
    guild_id: GuildId,
    told: Option<ChannelId>,
) -> anyhow::Result<()> {
    // The bot's own joins and leaves change its voice state too, but hold the lock until the
    // binding is right again: hence the cache is read, not the event that led here.
    let lock = guild_voice_state(guild_id);
    let mut state = lock.lock().await;

    let channel_manager = ctx
        .data
        .read()
        .await
        .get::<ChannelManager>()
        .context("Could not get ChannelManager")?
        .clone();
    let bound = channel_manager.get_voice_channel_id(&guild_id);
    let at = bot_voice_channel(ctx, guild_id);
    if at.is_none() && told.is_some() {
        // Out since: a later event tells of it, or a new gateway session, after which `cache_ready`
        // rejoins the bound channel.
        return Ok(());
    }
    match placement(bound, at, state.rejoining) {
        Placement::AsBound => Ok(()),
        Placement::Moved(to) => {
            info!(?guild_id, ?bound, ?to, "Moved to another voice channel");
            if let Some(text_channel_id) = channel_manager.get_text_channel_id(&guild_id) {
                channel_manager.join(guild_id, to, text_channel_id);
            }
            Ok(())
        }
        Placement::Out => {
            info!(?guild_id, ?bound, "Disconnected from the voice channel");
            leave_locked(ctx, &mut state, &channel_manager, guild_id).await
        }
    }
}

async fn rejoin_after_disconnect(
    ctx: &SerenityContext,
    guild_id: GuildId,
    expected_generation: u64,
) -> anyhow::Result<()> {
    let lock = guild_voice_state(guild_id);
    let mut state = lock.lock().await;

    if state.generation != expected_generation {
        return Ok(());
    }

    let channel_manager = ctx
        .data
        .read()
        .await
        .get::<ChannelManager>()
        .context("Could not get ChannelManager")?
        .clone();
    let Some(voice_channel_id) = channel_manager.get_voice_channel_id(&guild_id) else {
        return Ok(());
    };

    let manager = songbird::get(ctx)
        .await
        .context("Songbird Voice client placed in at initialization.")?
        .clone();

    join_with_retry(ctx, &mut state, &manager, guild_id, voice_channel_id, true).await?;
    drop(state);
    info!(?guild_id, ?voice_channel_id, "Reconnected to voice channel");
    Ok(())
}

struct VoiceDisconnectHandler {
    ctx: SerenityContext,
    guild_id: GuildId,
    generation: u64,
}

#[async_trait]
impl VoiceEventHandler for VoiceDisconnectHandler {
    async fn act(&self, evt: &EventContext<'_>) -> Option<Event> {
        let EventContext::DriverDisconnect(data) = evt else {
            return None;
        };
        if !should_reconnect_after_disconnect(data.kind, data.reason) {
            return None;
        }

        warn!(
            guild_id = ?self.guild_id,
            kind = ?data.kind,
            reason = ?data.reason,
            generation = self.generation,
            "Voice driver disconnected unexpectedly; scheduling reconnect"
        );

        let ctx = self.ctx.clone();
        let guild_id = self.guild_id;
        let generation = self.generation;
        tokio::spawn(async move {
            if let Err(e) = rejoin_after_disconnect(&ctx, guild_id, generation).await {
                warn!(?guild_id, "Failed to reconnect to voice channel: {e:?}");
            }
        });

        Some(Event::Cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_reconnect_after_disconnect() {
        // Intentional / Discord-forbidden reconnects.
        assert!(!should_reconnect_after_disconnect(
            DisconnectKind::Runtime,
            None,
        ));
        assert!(!should_reconnect_after_disconnect(
            DisconnectKind::Runtime,
            Some(DisconnectReason::Requested),
        ));
        assert!(!should_reconnect_after_disconnect(
            DisconnectKind::Runtime,
            Some(DisconnectReason::AttemptDiscarded),
        ));
        assert!(!should_reconnect_after_disconnect(
            DisconnectKind::Runtime,
            Some(DisconnectReason::WsClosed(Some(
                VoiceCloseCode::Disconnected
            ))),
        ));
        assert!(!should_reconnect_after_disconnect(
            DisconnectKind::Runtime,
            Some(DisconnectReason::WsClosed(Some(
                VoiceCloseCode::RateLimited
            ))),
        ));
        assert!(!should_reconnect_after_disconnect(
            DisconnectKind::Runtime,
            Some(DisconnectReason::WsClosed(Some(
                VoiceCloseCode::CallTerminated
            ))),
        ));

        // Unexpected session invalidation / driver failure (including Connect from a mid-session
        // gateway server/state update): must renew via gateway.
        assert!(should_reconnect_after_disconnect(
            DisconnectKind::Connect,
            Some(DisconnectReason::WsClosed(Some(
                VoiceCloseCode::SessionInvalid
            ))),
        ));
        assert!(should_reconnect_after_disconnect(
            DisconnectKind::Connect,
            Some(DisconnectReason::TimedOut),
        ));
        assert!(should_reconnect_after_disconnect(
            DisconnectKind::Runtime,
            Some(DisconnectReason::WsClosed(Some(
                VoiceCloseCode::SessionInvalid
            ))),
        ));
        assert!(should_reconnect_after_disconnect(
            DisconnectKind::Runtime,
            Some(DisconnectReason::WsClosed(None)),
        ));
        assert!(should_reconnect_after_disconnect(
            DisconnectKind::Reconnect,
            Some(DisconnectReason::TimedOut),
        ));
        assert!(should_reconnect_after_disconnect(
            DisconnectKind::Reconnect,
            Some(DisconnectReason::Io),
        ));
    }

    #[test]
    fn test_channel_left() {
        let ch_a = ChannelId::new(1);
        let ch_b = ChannelId::new(2);

        assert_eq!(channel_left(Some(ch_a), None), Some(ch_a));
        assert_eq!(channel_left(Some(ch_a), Some(ch_b)), Some(ch_a));
        assert_eq!(channel_left(Some(ch_a), Some(ch_a)), None);
        assert_eq!(channel_left(None, Some(ch_a)), None);
    }

    #[test]
    fn test_placement() {
        let ch_a = ChannelId::new(1);
        let ch_b = ChannelId::new(2);

        assert_eq!(placement(Some(ch_a), Some(ch_a), false), Placement::AsBound);
        assert_eq!(
            placement(Some(ch_a), Some(ch_b), false),
            Placement::Moved(ch_b)
        );
        assert_eq!(placement(Some(ch_a), None, false), Placement::Out);

        // Joining failed, whatever Discord made of it, or is under way.
        assert_eq!(placement(Some(ch_a), None, true), Placement::AsBound);
        assert_eq!(placement(Some(ch_a), Some(ch_b), true), Placement::AsBound);

        // After a leave, or during a first join, which binds the channel once it succeeds.
        assert_eq!(placement(None, None, false), Placement::AsBound);
        assert_eq!(placement(None, Some(ch_a), false), Placement::AsBound);
    }

    #[test]
    fn test_should_retry_join_after_reset() {
        let ch_a = ChannelId::new(1);
        let ch_b = ChannelId::new(2);

        // Retry when not in voice or already in the target channel.
        assert!(should_retry_join_after_reset(
            &JoinError::TimedOut,
            None,
            ch_b
        ));
        assert!(should_retry_join_after_reset(
            &JoinError::Dropped,
            None,
            ch_b
        ));
        assert!(should_retry_join_after_reset(
            &JoinError::Driver(songbird::error::ConnectionError::TimedOut),
            Some(ch_a),
            ch_a,
        ));

        // Do not tear down a live connection in channel A when moving to channel B fails.
        assert!(!should_retry_join_after_reset(
            &JoinError::TimedOut,
            Some(ch_a),
            ch_b,
        ));
        assert!(!should_retry_join_after_reset(
            &JoinError::Driver(songbird::error::ConnectionError::TimedOut),
            Some(ch_a),
            ch_b,
        ));

        // Non-retryable gateway send errors.
        assert!(!should_retry_join_after_reset(
            &JoinError::NoSender,
            None,
            ch_a
        ));
        assert!(!should_retry_join_after_reset(
            &JoinError::NoCall,
            None,
            ch_a
        ));
    }
}
