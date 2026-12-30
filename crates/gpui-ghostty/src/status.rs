//! OSC 7501 program status, scoped to a single terminal.
use std::sync::Arc;

/// What a program reports about its current activity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

/// A single record. The empty id denotes the root. Titles and messages are
/// untrusted program text and should never be interpreted as markup.
#[derive(Debug, PartialEq, Eq)]
pub struct ProgramRecord {
    pub id: String,
    pub state: ProgramState,
    pub title: String,
    pub message: String,
    /// Explicit app name. Use ProgramStatus::app for inherited names.
    pub app: Option<String>,
    /// Permission, question or auth, only when blocked.
    pub kind: Option<String>,
    /// Percentage when working or blocked.
    pub progress: Option<u8>,
}

/// Complete OSC 7501 snapshot emitted by a Terminal. Updates can coalesce.
/// An empty snapshot clears every previously displayed record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramStatus {
    records: Vec<Arc<ProgramRecord>>,
}

impl ProgramStatus {
    /// Iterate from least to most recently updated.
    pub fn records(&self) -> impl DoubleEndedIterator<Item = &ProgramRecord> + ExactSizeIterator {
        self.records.iter().map(AsRef::as_ref)
    }

    /// Look up a record by id. Use "" for the root.
    pub fn get(&self, id: &str) -> Option<&ProgramRecord> {
        self.records().find(|record| record.id == id)
    }

    /// Resolve a record's app from the nearest ancestor that supplies one.
    pub fn app(&self, id: &str) -> Option<&str> {
        let mut current = id;
        loop {
            if let Some(app) = self.get(current).and_then(|record| record.app.as_deref()) {
                return Some(app);
            }
            if current.is_empty() {
                return None;
            }
            current = current.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
}

#[derive(Default)]
pub(crate) struct StatusStore {
    current: ProgramStatus,
    changed: bool,
}

impl StatusStore {
    pub(crate) fn replace(&mut self, record: ProgramRecord) {
        const MAX_RECORDS: usize = 256;
        let records = &mut self.current.records;
        if let Some(index) = records.iter().position(|old| old.id == record.id) {
            records.remove(index);
        } else if records.len() == MAX_RECORDS {
            records.remove(0);
        }
        records.push(Arc::new(record));
        self.changed = true;
    }

    fn remove(&mut self, matches: impl Fn(&ProgramRecord) -> bool) -> bool {
        let before = self.current.records.len();
        self.current.records.retain(|record| !matches(record));
        let removed = before != self.current.records.len();
        self.changed |= removed;
        removed
    }

    pub(crate) fn clear(&mut self, id: &str) -> bool {
        self.remove(|record| {
            id.is_empty()
                || record.id == id
                || record
                    .id
                    .strip_prefix(id)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
    }

    pub(crate) fn expire(&mut self) -> bool {
        self.remove(|record| matches!(record.state, ProgramState::Working | ProgramState::Blocked))
    }

    pub(crate) fn take(&mut self, process_alive: bool) -> Option<ProgramStatus> {
        if !process_alive {
            self.expire();
        }
        std::mem::take(&mut self.changed).then(|| self.current.clone())
    }
}
