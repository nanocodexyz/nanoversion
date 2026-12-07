use nanoversion_core::{Path, Refusal};
use std::fmt;

#[derive(Debug)]
pub enum NvError {
    Usage(String),
    Refused(Refusal),
    Io { what: String, error: std::io::Error },
    State { what: String },
    Conflict { paths: Vec<Path> },
    Full { bound: &'static str, value: u64 },
}

impl From<Refusal> for NvError {
    fn from(refusal: Refusal) -> Self {
        NvError::Refused(refusal)
    }
}

impl From<nanoversion_core::StoreError> for NvError {
    fn from(error: nanoversion_core::StoreError) -> Self {
        NvError::Refused(Refusal::Store(error))
    }
}

pub fn io(what: impl fmt::Display) -> impl FnOnce(std::io::Error) -> NvError {
    move |error| NvError::Io {
        what: what.to_string(),
        error,
    }
}

pub fn io_at<'a>(verb: &'a str, path: &'a std::path::Path) -> impl FnOnce(std::io::Error) -> NvError + 'a {
    move |error| NvError::Io {
        what: format!("{verb} {}", path.display()),
        error,
    }
}

pub fn state(what: impl fmt::Display) -> NvError {
    NvError::State { what: what.to_string() }
}

impl fmt::Display for NvError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NvError::Usage(text) => write!(formatter, "{text}"),
            NvError::Refused(Refusal::Conflict(conflict)) => {
                write!(formatter, "conflict in {} paths:", conflict.paths.len())?;
                conflict
                    .paths
                    .iter()
                    .try_for_each(|path| write!(formatter, "\n  {}", path.as_str()))
            }
            NvError::Refused(refusal) => write!(formatter, "refused: {refusal:?}"),
            NvError::Io { what, error } => write!(formatter, "{what}: {error}"),
            NvError::State { what } => write!(formatter, "{what}"),
            NvError::Conflict { paths } => {
                write!(formatter, "local changes conflict with incoming changes in {} paths:", paths.len())?;
                paths.iter().try_for_each(|path| write!(formatter, "\n  {}", path.as_str()))
            }
            NvError::Full { bound, value } => write!(formatter, "full: {bound} {value}"),
        }
    }
}
