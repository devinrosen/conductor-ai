//! What a person hears of the queue on runkon-queue, in conductor's own notifications (#4020).
//!
//! | runkon's event | conductor's notification |
//! |---|---|
//! | `queue.item_parked` | `queue.item_parked`, but not for a ticket that isn't ready, nor for a merge the runner retries itself after a transient GitHub error (#4265) |
//! | `pool.*`, `run.*` | the same name, only to hooks that ask for it by name or prefix |
//! | `queue.item_sent_back` | none, only a line in the log: the PR is prepared again and nobody is asked (#4351) |
//! | any other | none |
//!
//! `queue.items_not_ready` and `queue.empty` are the driver's
//! ([`QueueDriver`](super::passes::QueueDriver)): runkon's own count parks only, so they would be
//! silent while an item waits behind a parked one and early while one is being fixed.

use std::sync::Arc;

use runkon_pool::Holder;
use runkon_queue::{ItemId, ParkReason, QueueEvent, QueueHost, ResumeReason};
use rusqlite::Connection;

use super::host::{host_error, ConductorQueueHost};
use super::mapping::{park_text, AfterLabel, KIND_NOT_READY};
use crate::notify::{
    fire_needs_conductor, fire_pool_or_run_event, fire_queue_empty, fire_queue_item_parked,
    fire_queue_items_not_ready, fire_release_ready, fire_release_started, NeedsConductorArgs,
    NotReadyTicket, PoolOrRunEvent, QueueEmptyArgs, QueueNotReadyArgs, QueueParkedArgs,
    ReleaseReadyArgs, ReleaseStartedArgs, SqliteDedupStore,
};
use crate::queue::check::held_questions;
use crate::queue::person::park_notice_kind;
use crate::queue::runner::QueueEmptySummary;
use crate::queue::store::after_label;
use crate::queue::{item_pr_url, QueueItem};

type HostResult<T> = std::result::Result<T, runkon_queue::QueueError>;

impl ConductorQueueHost {
    /// Take in an event, of runkon's runner or of a change the host made, and tell a person what
    /// conductor has a notification for.
    pub(super) fn deliver(&self, event: &QueueEvent) -> HostResult<()> {
        self.saw(event);
        match event {
            QueueEvent::ItemParked { item, reason, .. } => self.item_parked(item, reason),
            QueueEvent::ItemSentBack {
                item, to, record, ..
            } => {
                let conn = self.open().map_err(host_error)?;
                if let Some(item) = self.get(item)? {
                    tracing::info!(
                        "queue: {} goes back to {to}: {}",
                        self.label(&conn, &item),
                        record.reason.text
                    );
                }
                Ok(())
            }
            QueueEvent::PoolGranted { .. }
            | QueueEvent::PoolWaiting { .. }
            | QueueEvent::RunSuspended { .. }
            | QueueEvent::RunResumed { .. } => self.pool_or_run(event),
            _ => Ok(()),
        }
    }

    fn item_parked(&self, id: &ItemId, reason: &ParkReason) -> HostResult<()> {
        let failed_step = self.take_failed_step(id);
        let conn = self.open().map_err(host_error)?;
        // The notice is the root's: it lists the items that wait behind it, which get none.
        let dependents = self.reconcile_waits(&conn)?.behind(id);
        if matches!(reason, ParkReason::NeedsPerson { kind, .. } if kind == KIND_NOT_READY) {
            return Ok(());
        }
        let Some(item) = self.get(id)? else {
            return Ok(());
        };
        // The runner retries its merge itself after a transient GitHub error, so nobody is asked
        // (#4265). The park after the last retry has no time set, and is announced.
        if item.payload.transient_retry_at.is_some() {
            return Ok(());
        }
        let view = self.view(&conn, &item)?;
        let after = after_label(&conn, &item).map_err(host_error)?;
        let label = view.label();
        let after = AfterLabel {
            other: after.as_deref(),
            held: item.payload.merge_hold.then_some(label.as_str()),
        };
        self.announce_park(
            &conn,
            &view,
            &park_text(reason, after),
            reason.run_id(),
            failed_step.as_deref(),
            &dependents,
        );
        Ok(())
    }

    /// Fire `queue.item_parked` for the parked `item`.
    pub(super) fn announce_park(
        &self,
        conn: &Connection,
        item: &QueueItem,
        reason: &str,
        run_id: Option<&str>,
        failed_step: Option<&str>,
        dependents: &[String],
    ) {
        let pr_url = item_pr_url(conn, &self.config, item).unwrap_or_else(|e| {
            tracing::warn!("queue: PR URL for {}: {e}", item.label());
            None
        });
        // A retried item that parks again on the same run parks at a later time.
        let dedup_key = format!("{}:{}:{}", item.id, run_id.unwrap_or(""), item.updated_at);
        fire_queue_item_parked(
            conn,
            &self.config.notifications,
            self.config.notify_hooks(),
            self.dedup_store(),
            &dedup_key,
            &QueueParkedArgs {
                repo_slug: &item.repo_slug,
                ticket: &item.ticket_source_id,
                ticket_url: &item.ticket_url,
                pr_number: item.pr_number,
                pr_url: pr_url.as_deref(),
                reason,
                kind: &park_notice_kind(item, self.now()),
                merge_run_id: item.merge_run_id.as_deref(),
                run_id,
                failed_step,
                dependents,
            },
        );
    }

    /// Fire `queue.items_not_ready` for the `held` tickets, together.
    pub(super) fn announce_not_ready(&self, conn: &Connection, held: &[QueueItem], key: &str) {
        let tickets: Vec<NotReadyTicket> = held_questions(held)
            .into_iter()
            .map(|(label, url, questions)| NotReadyTicket {
                label,
                url,
                questions,
            })
            .collect();
        fire_queue_items_not_ready(
            conn,
            &self.config.notifications,
            self.config.notify_hooks(),
            self.dedup_store(),
            key,
            &QueueNotReadyArgs { tickets: &tickets },
        );
    }

    /// Fire `queue.empty`.
    pub(super) fn announce_empty(&self, conn: &Connection, summary: &QueueEmptySummary) {
        fire_queue_empty(
            conn,
            &self.config.notifications,
            self.config.notify_hooks(),
            self.dedup_store(),
            &summary.dedup_key,
            &QueueEmptyArgs {
                merged: summary.merged,
                closed: summary.closed,
                parked: summary.parked,
                cancelled: summary.cancelled,
                parked_tickets: &summary.parked_tickets,
                failed: &summary.buckets.failed,
                needs_sign_off: &summary.buckets.needs_sign_off,
                waiting: &summary.buckets.waiting,
                already_fixed: &summary.buckets.already_fixed,
            },
        );
    }

    /// Fire `queue.release_ready` (#3819), deduped on `key`.
    pub(super) fn announce_release_ready(
        &self,
        conn: &Connection,
        key: &str,
        args: &ReleaseReadyArgs<'_>,
    ) {
        fire_release_ready(
            conn,
            &self.config.notifications,
            self.config.notify_hooks(),
            self.dedup_store(),
            key,
            args,
        );
    }

    /// Fire `queue.release_started` (#3819), deduped on `key`.
    pub(super) fn announce_release_started(
        &self,
        conn: &Connection,
        key: &str,
        args: &ReleaseStartedArgs<'_>,
    ) {
        fire_release_started(
            conn,
            &self.config.notifications,
            self.config.notify_hooks(),
            self.dedup_store(),
            key,
            args,
        );
    }

    /// Fire `queue.needs_conductor` (#3819), deduped on `key`.
    pub(super) fn announce_needs_conductor(
        &self,
        conn: &Connection,
        key: &str,
        args: &NeedsConductorArgs<'_>,
    ) {
        fire_needs_conductor(
            conn,
            &self.config.notifications,
            self.config.notify_hooks(),
            self.dedup_store(),
            key,
            args,
        );
    }

    fn pool_or_run(&self, event: &QueueEvent) -> HostResult<()> {
        let pool_name;
        let (pool, run_id, step, reason) = match event {
            QueueEvent::PoolGranted { pool, holder, .. }
            | QueueEvent::PoolWaiting { pool, holder, .. } => {
                pool_name = pool.to_string();
                let (run_id, step) = match holder {
                    Holder::Run { run_id, step } => (run_id.as_str(), step.as_str()),
                    Holder::QueueItem { .. } | Holder::Process { .. } => ("", ""),
                };
                (pool_name.as_str(), run_id, step, "")
            }
            QueueEvent::RunSuspended {
                run_id, pool, step, ..
            } => {
                pool_name = pool.to_string();
                (pool_name.as_str(), run_id.as_str(), step.as_str(), "")
            }
            QueueEvent::RunResumed { run_id, reason, .. } => match reason {
                ResumeReason::Granted { pool } => {
                    pool_name = pool.to_string();
                    (pool_name.as_str(), run_id.as_str(), "", "granted")
                }
                ResumeReason::Died => ("", run_id.as_str(), "", "died"),
                ResumeReason::Unpaused => ("", run_id.as_str(), "", "unpaused"),
                ResumeReason::Retried { step } => (
                    "",
                    run_id.as_str(),
                    step.as_deref().unwrap_or(""),
                    "retried",
                ),
            },
            _ => return Ok(()),
        };
        let conn = self.open().map_err(host_error)?;
        let item = match event.item() {
            Some(id) => self.get(id)?,
            None => None,
        };
        let label = item.map(|item| self.describe(&item));
        let reference = label.and_then(|l| l.reference).unwrap_or_default();
        let (repo_slug, ticket) = reference.rsplit_once('#').unwrap_or_default();
        fire_pool_or_run_event(
            &conn,
            &self.config.notifications,
            self.config.notify_hooks(),
            &PoolOrRunEvent {
                name: event.name(),
                repo_slug,
                ticket,
                pool,
                run_id,
                step,
                reason,
            },
        );
        Ok(())
    }

    /// The dedup claim goes through the database the host works on, not the default.
    fn dedup_store(&self) -> Arc<SqliteDedupStore> {
        Arc::new(SqliteDedupStore::new(self.db.clone()))
    }
}
