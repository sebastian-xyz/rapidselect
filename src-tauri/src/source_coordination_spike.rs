use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Debug)]
enum IdentityKind {
    Path(PathBuf),
    Asset(String),
}

#[derive(Clone, Debug)]
pub struct NativePathOrAssetId(IdentityKind);

#[derive(Debug)]
pub enum PathIdentityError {
    Canonicalize { path: PathBuf, message: String },
    NonUtf8 { path: PathBuf },
    EmptyAssetId,
}

impl fmt::Display for PathIdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canonicalize { path, message } => {
                write!(
                    formatter,
                    "cannot canonicalize path identity for {}: {message}",
                    path.display()
                )
            }
            Self::NonUtf8 { path } => write!(
                formatter,
                "path identity is not losslessly representable as UTF-8: {}",
                path.display()
            ),
            Self::EmptyAssetId => write!(formatter, "asset identity must not be empty"),
        }
    }
}

impl std::error::Error for PathIdentityError {}

impl NativePathOrAssetId {
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, PathIdentityError> {
        let path = path.as_ref();
        let canonical = fs::canonicalize(path).map_err(|error| {
            if path.as_os_str().to_str().is_none() {
                PathIdentityError::NonUtf8 {
                    path: path.to_path_buf(),
                }
            } else {
                PathIdentityError::Canonicalize {
                    path: path.to_path_buf(),
                    message: error.to_string(),
                }
            }
        })?;
        let canonical = strip_verbatim_prefix(canonical);
        if canonical.as_os_str().to_str().is_none() {
            return Err(PathIdentityError::NonUtf8 { path: canonical });
        }
        Ok(Self(IdentityKind::Path(canonical)))
    }

    pub fn from_asset(identity: impl Into<String>) -> Result<Self, PathIdentityError> {
        let identity = identity.into();
        if identity.trim().is_empty() {
            return Err(PathIdentityError::EmptyAssetId);
        }
        Ok(Self(IdentityKind::Asset(identity)))
    }
}

impl PartialEq for NativePathOrAssetId {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (IdentityKind::Path(left), IdentityKind::Path(right)) => {
                left.components().eq(right.components())
            }
            (IdentityKind::Asset(left), IdentityKind::Asset(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for NativePathOrAssetId {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum IdentityRef<'a> {
    Path(&'a Path),
    Asset(&'a str),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum IdentityDto {
    Path(String),
    Asset(String),
}

impl Serialize for NativePathOrAssetId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match &self.0 {
            IdentityKind::Path(path) => {
                if path.as_os_str().to_str().is_none() {
                    return Err(S::Error::custom("path identity is not valid UTF-8"));
                }
                IdentityRef::Path(path).serialize(serializer)
            }
            IdentityKind::Asset(identity) => IdentityRef::Asset(identity).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for NativePathOrAssetId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match IdentityDto::deserialize(deserializer)? {
            IdentityDto::Path(path) => Self::from_path(path).map_err(D::Error::custom),
            IdentityDto::Asset(identity) => Self::from_asset(identity).map_err(D::Error::custom),
        }
    }
}

#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

#[cfg(not(windows))]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceVersion {
    pub identity: NativePathOrAssetId,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomaticReason {
    Refresh,
    Recover,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationKind {
    Open,
    Automatic,
}

#[derive(Clone, Debug)]
pub struct OperationSnapshot {
    pub intent_counter: u64,
    pub invalidation_counter: u64,
    pub committed_open_ticket: Option<u64>,
    pub generation: u64,
    pub source_version: Option<SourceVersion>,
}

impl From<&CoordinatorDescriptor> for OperationSnapshot {
    fn from(descriptor: &CoordinatorDescriptor) -> Self {
        Self {
            intent_counter: descriptor.intent_counter,
            invalidation_counter: descriptor.invalidation_counter,
            committed_open_ticket: descriptor.committed_open_ticket,
            generation: descriptor.generation,
            source_version: descriptor.committed_source.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AutomaticRequest {
    pub reason: AutomaticReason,
    pub expected: OperationSnapshot,
    pub expected_last_automatic_ticket: u64,
    pub prepared_source: SourceVersion,
}

impl AutomaticRequest {
    pub fn new(
        reason: AutomaticReason,
        descriptor: &CoordinatorDescriptor,
        prepared_source: SourceVersion,
    ) -> Self {
        Self {
            reason,
            expected: OperationSnapshot::from(descriptor),
            expected_last_automatic_ticket: descriptor.last_automatic_ticket,
            prepared_source,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoordinatorDescriptor {
    pub next_ticket: u64,
    pub intent_counter: u64,
    pub invalidation_counter: u64,
    pub latest_open: Option<u64>,
    pub committed_open_ticket: Option<u64>,
    pub generation: u64,
    pub committed_source: Option<SourceVersion>,
    pub last_automatic_ticket: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Invalidated,
    NoSource,
    NewerOpen,
    NewerAutomatic,
    SourceChanged,
    UnknownTicket,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum BeginOutcome {
    Issued {
        ticket: u64,
        descriptor: CoordinatorDescriptor,
    },
    Rejected {
        descriptor: CoordinatorDescriptor,
        reason: Reason,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum TerminalOutcome {
    Committed {
        descriptor: CoordinatorDescriptor,
    },
    Superseded {
        descriptor: CoordinatorDescriptor,
        reason: Reason,
    },
    Failed {
        error: String,
        descriptor: CoordinatorDescriptor,
    },
}

#[derive(Clone, Debug)]
struct Operation {
    kind: OperationKind,
    #[allow(dead_code)] // Retained as the reason tag for the later integration package.
    reason: Option<AutomaticReason>,
    intent_counter: u64,
    invalidation_counter: u64,
    committed_open_ticket: Option<u64>,
    generation: u64,
    source_version: Option<SourceVersion>,
    prepared_source: SourceVersion,
}

#[derive(Debug, Default)]
struct State {
    next_ticket: u64,
    intent_counter: u64,
    invalidation_counter: u64,
    latest_open: Option<u64>,
    committed_open_ticket: Option<u64>,
    generation: u64,
    committed_source: Option<SourceVersion>,
    pending: HashMap<u64, Operation>,
    completed: HashMap<u64, TerminalOutcome>,
    issued_tickets: HashSet<u64>,
    last_automatic_ticket: u64,
}

#[derive(Debug, Default)]
pub struct SourceCoordinator {
    state: Mutex<State>,
}

impl SourceCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn descriptor_locked(state: &State) -> CoordinatorDescriptor {
        CoordinatorDescriptor {
            next_ticket: state.next_ticket,
            intent_counter: state.intent_counter,
            invalidation_counter: state.invalidation_counter,
            latest_open: state.latest_open,
            committed_open_ticket: state.committed_open_ticket,
            generation: state.generation,
            committed_source: state.committed_source.clone(),
            last_automatic_ticket: state.last_automatic_ticket,
        }
    }

    pub fn descriptor(&self) -> CoordinatorDescriptor {
        Self::descriptor_locked(&self.lock())
    }

    fn unknown_outcome(state: &State) -> TerminalOutcome {
        TerminalOutcome::Superseded {
            descriptor: Self::descriptor_locked(state),
            reason: Reason::UnknownTicket,
        }
    }

    fn cleanup_locked(state: &mut State, ticket: u64, kind: OperationKind) {
        state.pending.remove(&ticket);
        if kind == OperationKind::Open && state.latest_open == Some(ticket) {
            state.latest_open = None;
        }
    }

    fn rejection_reason(state: &State, ticket: u64, operation: &Operation) -> Option<Reason> {
        if operation.invalidation_counter != state.invalidation_counter {
            return Some(Reason::Invalidated);
        }
        if operation.kind == OperationKind::Automatic
            && (state.committed_source.is_none() || operation.source_version.is_none())
        {
            return Some(Reason::NoSource);
        }

        match operation.kind {
            OperationKind::Open => {
                if state.latest_open != Some(ticket)
                    || operation.intent_counter != state.intent_counter
                    || operation.committed_open_ticket != state.committed_open_ticket
                {
                    return Some(Reason::NewerOpen);
                }
            }
            OperationKind::Automatic => {
                if state.latest_open.is_some()
                    || operation.intent_counter != state.intent_counter
                    || operation.committed_open_ticket != state.committed_open_ticket
                {
                    return Some(Reason::NewerOpen);
                }
                if state.last_automatic_ticket != ticket {
                    return Some(Reason::NewerAutomatic);
                }
            }
        }

        if operation.generation != state.generation
            || operation.source_version != state.committed_source
        {
            return Some(Reason::SourceChanged);
        }
        None
    }

    pub fn begin_open(&self, prepared_source: SourceVersion) -> BeginOutcome {
        let mut state = self.lock();
        if let Some(previous) = state.latest_open {
            Self::cleanup_locked(&mut state, previous, OperationKind::Open);
            let outcome = TerminalOutcome::Superseded {
                descriptor: Self::descriptor_locked(&state),
                reason: Reason::NewerOpen,
            };
            state.completed.insert(previous, outcome);
        }

        state.next_ticket += 1;
        state.intent_counter += 1;
        let ticket = state.next_ticket;
        let operation = Operation {
            kind: OperationKind::Open,
            reason: None,
            intent_counter: state.intent_counter,
            invalidation_counter: state.invalidation_counter,
            committed_open_ticket: state.committed_open_ticket,
            generation: state.generation,
            source_version: state.committed_source.clone(),
            prepared_source,
        };
        state.issued_tickets.insert(ticket);
        state.latest_open = Some(ticket);
        state.pending.insert(ticket, operation);
        BeginOutcome::Issued {
            ticket,
            descriptor: Self::descriptor_locked(&state),
        }
    }

    pub fn begin_automatic(&self, request: AutomaticRequest) -> BeginOutcome {
        let mut state = self.lock();
        let expected = request.expected;
        let reason = if expected.invalidation_counter != state.invalidation_counter {
            Some(Reason::Invalidated)
        } else if state.committed_source.is_none() || expected.source_version.is_none() {
            Some(Reason::NoSource)
        } else if state.latest_open.is_some()
            || expected.intent_counter != state.intent_counter
            || expected.committed_open_ticket != state.committed_open_ticket
        {
            Some(Reason::NewerOpen)
        } else if request.expected_last_automatic_ticket != state.last_automatic_ticket {
            Some(Reason::NewerAutomatic)
        } else if expected.generation != state.generation
            || expected.source_version != state.committed_source
        {
            Some(Reason::SourceChanged)
        } else {
            None
        };

        if let Some(reason) = reason {
            return BeginOutcome::Rejected {
                descriptor: Self::descriptor_locked(&state),
                reason,
            };
        }

        state.next_ticket += 1;
        let ticket = state.next_ticket;
        let operation = Operation {
            kind: OperationKind::Automatic,
            reason: Some(request.reason),
            intent_counter: expected.intent_counter,
            invalidation_counter: expected.invalidation_counter,
            committed_open_ticket: expected.committed_open_ticket,
            generation: expected.generation,
            source_version: expected.source_version,
            prepared_source: request.prepared_source,
        };
        state.issued_tickets.insert(ticket);
        state.last_automatic_ticket = ticket;
        state.pending.insert(ticket, operation);
        BeginOutcome::Issued {
            ticket,
            descriptor: Self::descriptor_locked(&state),
        }
    }

    pub fn commit(&self, ticket: u64) -> TerminalOutcome {
        let mut state = self.lock();
        if let Some(outcome) = state.completed.get(&ticket) {
            return outcome.clone();
        }
        let Some(operation) = state.pending.get(&ticket).cloned() else {
            return Self::unknown_outcome(&state);
        };

        if let Some(reason) = Self::rejection_reason(&state, ticket, &operation) {
            Self::cleanup_locked(&mut state, ticket, operation.kind);
            let outcome = TerminalOutcome::Superseded {
                descriptor: Self::descriptor_locked(&state),
                reason,
            };
            state.completed.insert(ticket, outcome.clone());
            return outcome;
        }

        state.generation += 1;
        state.committed_source = Some(operation.prepared_source.clone());
        if operation.kind == OperationKind::Open {
            state.committed_open_ticket = Some(ticket);
            state.latest_open = None;
        }
        Self::cleanup_locked(&mut state, ticket, operation.kind);
        let outcome = TerminalOutcome::Committed {
            descriptor: Self::descriptor_locked(&state),
        };
        state.completed.insert(ticket, outcome.clone());
        outcome
    }

    pub fn fail(&self, ticket: u64, error: String) -> TerminalOutcome {
        let mut state = self.lock();
        if let Some(outcome) = state.completed.get(&ticket) {
            return outcome.clone();
        }
        let Some(operation) = state.pending.get(&ticket).cloned() else {
            return Self::unknown_outcome(&state);
        };

        let reason = Self::rejection_reason(&state, ticket, &operation);
        Self::cleanup_locked(&mut state, ticket, operation.kind);
        let descriptor = Self::descriptor_locked(&state);
        let outcome = match reason {
            Some(reason) => TerminalOutcome::Superseded { descriptor, reason },
            None => TerminalOutcome::Failed { error, descriptor },
        };
        state.completed.insert(ticket, outcome.clone());
        outcome
    }

    pub fn invalidate(&self) -> CoordinatorDescriptor {
        let mut state = self.lock();
        let pending = std::mem::take(&mut state.pending);
        state.intent_counter += 1;
        state.invalidation_counter += 1;
        state.generation += 1;
        state.latest_open = None;
        state.committed_open_ticket = None;
        state.committed_source = None;
        state.last_automatic_ticket = state.next_ticket;
        let descriptor = Self::descriptor_locked(&state);
        for ticket in pending.keys() {
            state.completed.insert(
                *ticket,
                TerminalOutcome::Superseded {
                    descriptor: descriptor.clone(),
                    reason: Reason::Invalidated,
                },
            );
        }
        descriptor
    }

    #[cfg(test)]
    pub fn fixture_replace_source(&self, generation: u64, source: SourceVersion) {
        let mut state = self.lock();
        state.generation = generation;
        state.committed_source = Some(source);
    }

    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.lock().pending.len()
    }

    #[cfg(test)]
    pub fn completed_count(&self) -> usize {
        self.lock().completed.len()
    }

    #[cfg(test)]
    pub fn issued_count(&self) -> usize {
        self.lock().issued_tickets.len()
    }
}
