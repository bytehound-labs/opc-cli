//! Cached connection dispatch, classified one-retry eviction, and
//! read-only recovery from recoverable per-item HRESULTs.
//!
//! The severed-RPC path below is shared by every operation. The
//! per-item path is deliberately read-only: a failed item HRESULT
//! proves nothing about whether a write was applied, so writes are
//! never retried on a fresh connection here.

use crate::backend::connector::ServerConnector;
use crate::com_worker::ComWorker;
use crate::com_worker::read::ReadOutcome;
use crate::errors::{OpcError, OpcResult};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[allow(clippy::cast_possible_wrap)]
fn is_connection_error(err: &OpcError) -> bool {
    if let OpcError::Com { source } = err {
        let code = source.code().0;
        code == windows::core::HRESULT(0x8007_06BA_u32 as i32).0
            || code == windows::core::HRESULT(0x8007_06BF_u32 as i32).0
            || code == windows::core::HRESULT(0x8007_06BE_u32 as i32).0
            || code == windows::core::HRESULT(0x8008_0005_u32 as i32).0
    } else {
        false
    }
}

/// Standard OPC DA per-item failures that a reconnect cannot cure:
/// the server understood the item and permanently rejected it on
/// type or rights, or the item does not exist in its address space
/// (`OPC_E_BADTYPE`, `OPC_E_BADRIGHTS`, `OPC_E_UNKNOWNITEMID`,
/// `OPC_E_INVALIDITEMID`). Everything else — including vendor codes
/// such as vendor-specific station-binding codes — is treated as potentially
/// caused by a stale per-connection station binding and is eligible
/// for one reconnect-and-retry, bounded by [`ItemErrorBackoffs`].
#[allow(clippy::cast_possible_wrap)]
fn is_recoverable_item_error(code: i32) -> bool {
    code < 0
        && code != windows::core::HRESULT(0xC004_0004_u32 as i32).0
        && code != windows::core::HRESULT(0xC004_0006_u32 as i32).0
        && code != windows::core::HRESULT(0xC004_0007_u32 as i32).0
        && code != windows::core::HRESULT(0xC004_0008_u32 as i32).0
}

/// Cooldown ladder applied after a reconnect retry that returned the
/// same per-item HRESULT: reconnect at most once per window.
const ITEM_ERROR_BACKOFF_STEPS: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(900),
];

#[derive(Debug)]
struct ItemErrorBackoffEntry {
    first_seen: Instant,
    cooldown_until: Instant,
    step: usize,
}

/// Per-`(server, HRESULT)` reconnect suppression for read recovery.
///
/// Keying by HRESULT (not just server) keeps a permanently failing
/// code from suppressing recovery for a different code on the same
/// server, and vice versa. Entries are cleared only when a retry on
/// a fresh connection no longer returns the code, so interleaved
/// successful reads of other items cannot reset the suppression.
#[derive(Debug, Default)]
pub(super) struct ItemErrorBackoffs {
    entries: HashMap<(String, i32), ItemErrorBackoffEntry>,
}

impl ItemErrorBackoffs {
    /// Claim one reconnect attempt for `(server, code)` at `now`.
    ///
    /// Returns the episode start when the attempt is allowed, or
    /// `None` while a previous attempt's cooldown is still running.
    fn claim(&mut self, server: &str, code: i32, now: Instant) -> Option<Instant> {
        let key = (server.to_string(), code);
        match self.entries.get_mut(&key) {
            None => {
                self.entries.insert(
                    key,
                    ItemErrorBackoffEntry {
                        first_seen: now,
                        cooldown_until: now + ITEM_ERROR_BACKOFF_STEPS[0],
                        step: 1,
                    },
                );
                Some(now)
            }
            Some(entry) if now < entry.cooldown_until => None,
            Some(entry) => {
                let episode_start = entry.first_seen;
                entry.cooldown_until = now + ITEM_ERROR_BACKOFF_STEPS[entry.step];
                entry.step = (entry.step + 1).min(ITEM_ERROR_BACKOFF_STEPS.len() - 1);
                Some(episode_start)
            }
        }
    }

    fn clear(&mut self, server: &str, code: i32) {
        self.entries.remove(&(server.to_string(), code));
    }
}

/// Claim recovery for the first recoverable code (in item order,
/// deduplicated) whose cooldown allows an attempt. A suppressed
/// code must not mask a different recoverable code later in a
/// mixed batch, so every distinct code gets its own claim attempt;
/// at most one reconnect still happens per read.
fn claim_first_recoverable(
    server_name: &str,
    item_errors: &[Option<i32>],
    backoffs: &mut ItemErrorBackoffs,
    now: Instant,
) -> Option<(i32, Instant)> {
    let mut seen: Vec<i32> = Vec::new();
    for code in item_errors.iter().flatten().copied() {
        if !is_recoverable_item_error(code) || seen.contains(&code) {
            continue;
        }
        seen.push(code);
        if let Some(episode_start) = backoffs.claim(server_name, code, now) {
            return Some((code, episode_start));
        }
    }
    None
}

impl<C: ServerConnector + 'static> ComWorker<C> {
    fn cached_server<'a>(
        cache: &'a mut HashMap<String, C::Server>,
        connector: &Arc<C>,
        server_name: &str,
    ) -> OpcResult<&'a mut C::Server> {
        match cache.entry(server_name.to_string()) {
            std::collections::hash_map::Entry::Occupied(e) => {
                tracing::trace!(target: "opc_da_client::com_worker", server = %server_name, "Cache hit");
                Ok(e.into_mut())
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                tracing::debug!(target: "opc_da_client::com_worker", server = %server_name, "Cache miss, connecting");
                let srv = connector.connect(server_name)?;
                tracing::debug!(target: "opc_da_client::com_worker", server = %server_name, "Connection established, added to pool");
                Ok(e.insert(srv))
            }
        }
    }

    fn reconnect(
        cache: &mut HashMap<String, C::Server>,
        connector: &Arc<C>,
        server_name: &str,
    ) -> OpcResult<()> {
        // Dropping the removed server disconnects the stale session
        // on this (COM worker) thread, matching normal cache teardown.
        cache.remove(server_name);
        let fresh_srv = connector.connect(server_name)?;
        cache.insert(server_name.to_string(), fresh_srv);
        Ok(())
    }

    pub(super) fn dispatch_with_retry<F, R>(
        cache: &mut HashMap<String, C::Server>,
        connector: &Arc<C>,
        server_name: &str,
        operation: F,
    ) -> OpcResult<R>
    where
        F: Fn(&C::Server) -> OpcResult<R>,
    {
        let result = {
            let server_ref = Self::cached_server(cache, connector, server_name)?;
            operation(server_ref)
        };

        match result {
            Err(e) if is_connection_error(&e) => {
                tracing::warn!(target: "opc_da_client::com_worker", server = %server_name, error = ?e, "Evicting stale connection");
                tracing::debug!(target: "opc_da_client::com_worker", server = %server_name, "Reconnecting");
                Self::reconnect(cache, connector, server_name).map_err(|connect_e| {
                    tracing::error!(target: "opc_da_client::com_worker", error = ?connect_e, "Reconnect failed");
                    connect_e
                })?;
                tracing::debug!(target: "opc_da_client::com_worker", server = %server_name, "Reconnection successful, pool updated");
                let fresh_ref = cache.get(server_name).ok_or_else(|| {
                    OpcError::Internal("fresh connection missing from pool".into())
                })?;
                operation(fresh_ref)
            }
            other => other,
        }
    }

    /// Read dispatch with recovery from recoverable per-item HRESULTs.
    ///
    /// A server can keep answering COM calls successfully while the
    /// items of one station fail with a vendor HRESULT on this
    /// connection (for example, every item of one station Bad while
    /// siblings stay Good).
    /// A fresh `IOPCServer` connection rebinds the station, which is
    /// what a caller-side service restart achieves implicitly. When
    /// the first attempt returns a recoverable code and the
    /// `(server, code)` cooldown allows it, evict, reconnect, and
    /// retry the read exactly once, logging whether the retry
    /// healed so field episodes are diagnosable after the fact.
    pub(super) fn dispatch_read_with_retry<F>(
        cache: &mut HashMap<String, C::Server>,
        connector: &Arc<C>,
        backoffs: &mut ItemErrorBackoffs,
        server_name: &str,
        operation: F,
    ) -> OpcResult<Vec<crate::provider::TagValue>>
    where
        F: Fn(&C::Server) -> OpcResult<ReadOutcome>,
    {
        let result = {
            let server_ref = Self::cached_server(cache, connector, server_name)?;
            operation(server_ref)
        };

        match result {
            Err(e) if is_connection_error(&e) => {
                tracing::warn!(target: "opc_da_client::com_worker", server = %server_name, error = ?e, "Evicting stale connection");
                Self::reconnect(cache, connector, server_name).map_err(|connect_e| {
                    tracing::error!(target: "opc_da_client::com_worker", error = ?connect_e, "Reconnect failed");
                    connect_e
                })?;
                let fresh_ref = cache.get(server_name).ok_or_else(|| {
                    OpcError::Internal("fresh connection missing from pool".into())
                })?;
                Ok(operation(fresh_ref)?.values)
            }
            Err(e) => Err(e),
            Ok(outcome) => Ok(Self::read_outcome_with_recovery(
                cache,
                connector,
                backoffs,
                server_name,
                &operation,
                outcome,
            )),
        }
    }

    fn read_outcome_with_recovery<F>(
        cache: &mut HashMap<String, C::Server>,
        connector: &Arc<C>,
        backoffs: &mut ItemErrorBackoffs,
        server_name: &str,
        operation: &F,
        first: ReadOutcome,
    ) -> Vec<crate::provider::TagValue>
    where
        F: Fn(&C::Server) -> OpcResult<ReadOutcome>,
    {
        let now = Instant::now();
        let Some((code, episode_start)) =
            claim_first_recoverable(server_name, &first.item_errors, backoffs, now)
        else {
            return first.values;
        };
        let hresult = format!("0x{:08X}", code.cast_unsigned());
        tracing::warn!(
            target: "opc_da_client::com_worker",
            server = %server_name,
            hresult = %hresult,
            episode_secs = now.duration_since(episode_start).as_secs(),
            "read returned recoverable per-item HRESULT; evicting cached connection and retrying once"
        );
        if let Err(connect_e) = Self::reconnect(cache, connector, server_name) {
            tracing::error!(
                target: "opc_da_client::com_worker",
                server = %server_name,
                hresult = %hresult,
                error = ?connect_e,
                "read-recovery reconnect failed; returning first attempt values"
            );
            return first.values;
        }
        let Some(fresh_ref) = cache.get(server_name) else {
            return first.values;
        };
        match operation(fresh_ref) {
            Ok(retry) => {
                let healed = !retry.item_errors.contains(&Some(code));
                if healed {
                    backoffs.clear(server_name, code);
                }
                tracing::warn!(
                    target: "opc_da_client::com_worker",
                    server = %server_name,
                    hresult = %hresult,
                    healed,
                    episode_secs = Instant::now().duration_since(episode_start).as_secs(),
                    "read-recovery retry completed"
                );
                retry.values
            }
            Err(e) => {
                tracing::warn!(
                    target: "opc_da_client::com_worker",
                    server = %server_name,
                    hresult = %hresult,
                    error = ?e,
                    "read-recovery retry failed; returning first attempt values"
                );
                first.values
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::cast_possible_wrap)]
    const VENDOR_CODE_EXAMPLE: i32 = 0xC004_1234_u32 as i32;
    #[allow(clippy::cast_possible_wrap)]
    const SECOND_VENDOR_CODE: i32 = 0xC004_5678_u32 as i32;

    #[test]
    fn classifier_recovers_vendor_codes_only() {
        assert!(is_recoverable_item_error(VENDOR_CODE_EXAMPLE));
        assert!(is_recoverable_item_error(SECOND_VENDOR_CODE));
        assert!(!is_recoverable_item_error(0));
        for code in [
            0xC004_0004_u32,
            0xC004_0006_u32,
            0xC004_0007_u32,
            0xC004_0008_u32,
        ] {
            #[allow(clippy::cast_possible_wrap)]
            let code = code as i32;
            assert!(
                !is_recoverable_item_error(code),
                "0x{code:08X} must not recover"
            );
        }
    }

    #[test]
    fn backoff_suppresses_until_cooldown_then_reclaims_same_episode() {
        let mut backoffs = ItemErrorBackoffs::default();
        let t0 = Instant::now();

        assert_eq!(backoffs.claim("Srv", VENDOR_CODE_EXAMPLE, t0), Some(t0));
        // Immediate repeats are suppressed (60s first window).
        assert_eq!(
            backoffs.claim("Srv", VENDOR_CODE_EXAMPLE, t0 + Duration::from_secs(30)),
            None
        );
        // A different HRESULT is not suppressed by the first code.
        assert_eq!(
            backoffs.claim("Srv", SECOND_VENDOR_CODE, t0 + Duration::from_secs(30)),
            Some(t0 + Duration::from_secs(30))
        );
        // After the window the same episode reclaims and advances.
        let t1 = t0 + Duration::from_secs(61);
        assert_eq!(backoffs.claim("Srv", VENDOR_CODE_EXAMPLE, t1), Some(t0));
        // Second window is the 300s step.
        assert_eq!(
            backoffs.claim("Srv", VENDOR_CODE_EXAMPLE, t1 + Duration::from_secs(299)),
            None
        );
        assert_eq!(
            backoffs.claim("Srv", VENDOR_CODE_EXAMPLE, t1 + Duration::from_secs(300)),
            Some(t0)
        );
    }

    #[test]
    fn claim_first_recoverable_skips_suppressed_codes_in_mixed_batch() {
        let mut backoffs = ItemErrorBackoffs::default();
        let t0 = Instant::now();
        // Put the offline-station code into cooldown first.
        assert_eq!(backoffs.claim("Srv", SECOND_VENDOR_CODE, t0), Some(t0));

        let errors = [Some(SECOND_VENDOR_CODE), Some(VENDOR_CODE_EXAMPLE)];
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(
            claim_first_recoverable("Srv", &errors, &mut backoffs, t1),
            Some((VENDOR_CODE_EXAMPLE, t1)),
            "a suppressed first code must not mask a later recoverable code"
        );

        // Both codes suppressed now: no claim.
        assert_eq!(
            claim_first_recoverable("Srv", &errors, &mut backoffs, t1),
            None
        );
        // Permanent codes and successes are never claimed.
        #[allow(clippy::cast_possible_wrap)]
        let permanent = 0xC004_0007_u32 as i32;
        assert_eq!(
            claim_first_recoverable("Srv", &[Some(permanent), None, Some(0)], &mut backoffs, t1),
            None
        );
    }

    #[test]
    fn backoff_clear_starts_a_fresh_episode() {
        let mut backoffs = ItemErrorBackoffs::default();
        let t0 = Instant::now();
        assert_eq!(backoffs.claim("Srv", VENDOR_CODE_EXAMPLE, t0), Some(t0));
        backoffs.clear("Srv", VENDOR_CODE_EXAMPLE);
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(backoffs.claim("Srv", VENDOR_CODE_EXAMPLE, t1), Some(t1));
    }
}
