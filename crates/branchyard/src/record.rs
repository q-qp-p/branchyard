//! The event log: each branch's [`RecordedEvent`]s in the store, numbered
//! from 1 in the branch and by feed position across the repository,
//! appended before the observer sees them.

use std::time::Duration;

use crate::live_trace::LiveTrace;
use crate::state::{Ending, Fence, Lease, Record, Store};
use crate::{Activity, BranchEvent, Error, FeedEvent, FeedPage, Observer, Page, RecordedEvent};
use branchyard_support::time::now_ms;

/// Most events one page returns.
pub(crate) const PAGE_MAX: usize = 10_000;

/// Appends one branch's activity and passes it to the observer.
pub(crate) struct Recorder {
    store: Store,
    branch: String,
    /// The turn's lease; appends fail once it is lost.
    fence: Option<Fence>,
    observer: Option<Observer>,
    /// The turn's live spans, when the turn is traced.
    live: Option<LiveTrace>,
}

impl Recorder {
    /// A recorder outside any turn, such as a merge or a delegation note.
    pub fn open(store: &Store, branch: &str, observer: Option<Observer>) -> Result<Self, Error> {
        Ok(Recorder {
            store: store.clone(),
            branch: branch.to_owned(),
            fence: None,
            observer,
            live: None,
        })
    }

    /// A recorder for the fenced turn.
    pub fn fenced(store: &Store, fence: &Fence, observer: Option<Observer>) -> Self {
        Recorder {
            store: store.clone(),
            branch: fence.branch.clone(),
            fence: Some(fence.clone()),
            observer,
            live: None,
        }
    }

    /// Open live spans for the turn this recorder writes, run by
    /// `harness`, a child of `parent` (the operation's `traceparent`) or of
    /// the span in scope. Nothing is built unless the process exports
    /// spans.
    pub fn trace_live(&mut self, harness: &str, parent: Option<&str>) {
        if branchyard_support::trace::enabled() {
            self.live = Some(LiveTrace::new(&self.branch, harness, parent));
        }
    }

    /// Append `activity`, then call the observer.
    pub fn record(&mut self, activity: Activity) -> Result<(), Error> {
        self.record_stamped(activity).map(|_| ())
    }

    /// [`Recorder::record`], returning the time the event was stamped with
    /// (milliseconds since the Unix epoch).
    pub fn record_stamped(&mut self, activity: Activity) -> Result<u64, Error> {
        let entry = RecordedEvent {
            at_ms: now_ms(),
            activity,
        };
        self.store
            .append(&self.branch, &entry, self.fence.as_ref())?;
        if let Some(live) = &mut self.live {
            live.observe(&entry.activity);
        }
        // A prompt that opened a live turn span is marked in the log, so no
        // reader in another process traces the turn again.
        let traced = match entry.activity {
            Activity::Prompt(_) => self.live.as_ref().and_then(LiveTrace::traceparent),
            _ => None,
        };
        if let Some(observer) = &self.observer {
            observe(
                observer,
                &BranchEvent {
                    branch: self.branch.clone(),
                    activity: entry.activity,
                },
            );
        }
        if let Some(traceparent) = traced {
            self.record(Activity::Traced { traceparent })?;
        }
        Ok(entry.at_ms)
    }
}

/// Tell `observer` of an event already in the log. The observer is the
/// caller's code (a console printing the line, a server fanning it out) and
/// may fail by panicking, as printing to a closed pipe does. The event is
/// recorded and the turn goes on: a reader that went away must not take the
/// turn it was watching with it (`by run | head -1` once left the branch
/// `interrupted` with its completed turn lost).
pub(crate) fn observe(observer: &Observer, event: &BranchEvent) {
    branchyard_support::survive_panic("tell the observer of an event", || observer(event));
}

impl Recorder {
    /// Write the turn's final record and its status event and release the
    /// lease, atomically; then call the observer.
    pub fn finish(&mut self, lease: Lease, record: &Record) -> Result<(), Error> {
        self.end(lease, &Ending::settled(record))
    }

    /// [`Recorder::finish`], with `activity`, which says why, in the same
    /// transaction.
    pub fn finish_saying(
        &mut self,
        lease: Lease,
        record: &Record,
        activity: Activity,
    ) -> Result<(), Error> {
        self.end(lease, &Ending::settled(record).after(activity))
    }

    fn end(&mut self, lease: Lease, ending: &Ending<'_>) -> Result<(), Error> {
        lease.finish(ending)?;
        for event in ending.events() {
            if let Some(live) = &mut self.live {
                live.observe(&event.activity);
            }
            if let Some(observer) = &self.observer {
                observe(
                    observer,
                    &BranchEvent {
                        branch: self.branch.clone(),
                        activity: event.activity.clone(),
                    },
                );
            }
        }
        Ok(())
    }
}

/// Every recorded event for `branch`, oldest first.
pub(crate) fn read(store: &Store, branch: &str) -> Result<Vec<RecordedEvent>, Error> {
    store.read(branch)?;
    let mut events = Vec::new();
    let mut cursor = 0;
    loop {
        let page = store.backend().events_since(branch, cursor, PAGE_MAX)?;
        let Some((last, _)) = page.last() else {
            return Ok(events);
        };
        cursor = *last;
        events.extend(page.into_iter().map(|(_, event)| event));
    }
}

/// Up to `limit` events of `branch` after `cursor`.
pub(crate) fn since(store: &Store, branch: &str, cursor: u64, limit: usize) -> Result<Page, Error> {
    let limit = limit.clamp(1, PAGE_MAX);
    let page = store.backend().events_since(branch, cursor, limit)?;
    let next_cursor = page.last().map_or(cursor, |(seq, _)| *seq);
    Ok(Page {
        events: page.into_iter().map(|(_, event)| event).collect(),
        next_cursor,
    })
}

/// [`since`], waiting up to `timeout` for the first event.
pub(crate) fn wait(
    store: &Store,
    branch: &str,
    cursor: u64,
    limit: usize,
    timeout: Duration,
) -> Result<Page, Error> {
    let found = store.wait(timeout, || {
        let page = since(store, branch, cursor, limit)?;
        Ok((!page.events.is_empty()).then_some(page))
    })?;
    Ok(found.unwrap_or(Page {
        events: Vec::new(),
        next_cursor: cursor,
    }))
}

/// Up to `limit` events of every branch after feed position `cursor`.
pub(crate) fn feed(store: &Store, cursor: u64, limit: usize) -> Result<FeedPage, Error> {
    let limit = limit.clamp(1, PAGE_MAX);
    let rows = store.backend().feed_since(cursor, limit)?;
    let next_cursor = rows.last().map_or(cursor, |row| row.id);
    Ok(FeedPage {
        events: rows
            .into_iter()
            .map(|row| FeedEvent {
                position: row.id,
                branch: row.branch,
                event: row.event,
            })
            .collect(),
        next_cursor,
    })
}

/// [`feed`], waiting up to `timeout` for the first event.
pub(crate) fn wait_feed(
    store: &Store,
    cursor: u64,
    limit: usize,
    timeout: Duration,
) -> Result<FeedPage, Error> {
    let found = store.wait(timeout, || {
        let page = feed(store, cursor, limit)?;
        Ok((!page.events.is_empty()).then_some(page))
    })?;
    Ok(found.unwrap_or(FeedPage {
        events: Vec::new(),
        next_cursor: cursor,
    }))
}
