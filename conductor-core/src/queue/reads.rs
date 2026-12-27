//! What one request reads of the queue, read once (#4498): the live items and the pools, each at
//! its first use, on one pair of stores. The step pools, a run's wait and its person request
//! share them, so a route doesn't list the queue or the pools again for each of them.

use std::cell::OnceCell;

use chrono::{DateTime, Utc};
use runkon_ops::PoolView;
use rusqlite::Connection;

use super::store::Stores;
use super::QueueItem;
use crate::error::Result;

/// The live queue items and the pools at one time, each read when it is first asked for.
pub struct QueueReads<'c> {
    conn: &'c Connection,
    now: DateTime<Utc>,
    stores: OnceCell<Stores<'c>>,
    items: OnceCell<Vec<QueueItem>>,
    views: OnceCell<Vec<PoolView>>,
}

impl<'c> QueueReads<'c> {
    /// The reads of `conn`, with the pools as they are now.
    pub fn now(conn: &'c Connection) -> Self {
        Self::at(conn, Utc::now())
    }

    /// The reads of `conn`, with the pools as they are at `now`.
    pub fn at(conn: &'c Connection, now: DateTime<Utc>) -> Self {
        QueueReads {
            conn,
            now,
            stores: OnceCell::new(),
            items: OnceCell::new(),
            views: OnceCell::new(),
        }
    }

    /// The stores, opened once.
    fn stores(&self) -> Result<&Stores<'c>> {
        if let Some(stores) = self.stores.get() {
            return Ok(stores);
        }
        let stores = Stores::on(self.conn)?;
        Ok(self.stores.get_or_init(|| stores))
    }

    /// The live queue items, in queue order, as [`super::list_live_items`] has them.
    pub fn items(&self) -> Result<&[QueueItem]> {
        if let Some(items) = self.items.get() {
            return Ok(items);
        }
        let rows = self.stores()?.open_rows(self.conn)?;
        let items = rows.into_iter().map(|row| row.view).collect();
        Ok(self.items.get_or_init(|| items))
    }

    /// Every pool at the time of these reads, for the queue's own rules.
    pub fn views(&self) -> Result<&[PoolView]> {
        if let Some(views) = self.views.get() {
            return Ok(views);
        }
        let views = self.stores()?.pool_views(self.now)?;
        Ok(self.views.get_or_init(|| views))
    }
}
