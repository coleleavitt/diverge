//! Small runtime primitives for Portage baseline behavior that has a direct
//! Rust equivalent. Python's dynamic import graph is covered separately by
//! compile-time public-module smoke tests.

use std::fmt;
use std::sync::OnceLock;

/// A thread-safe lazy value that also caches initialization failures.
#[derive(Debug)]
pub struct LazyResult<T, E> {
    value: OnceLock<Result<T, E>>,
}

impl<T, E> LazyResult<T, E> {
    pub const fn new() -> Self {
        Self {
            value: OnceLock::new(),
        }
    }

    pub fn get_or_init(&self, initialize: impl FnOnce() -> Result<T, E>) -> Result<&T, &E> {
        self.value.get_or_init(initialize).as_ref()
    }
}

impl<T, E> Default for LazyResult<T, E> {
    fn default() -> Self {
        Self::new()
    }
}

/// Display view for a raw dependency argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DependencyArg<'a> {
    argument: &'a str,
}

impl<'a> DependencyArg<'a> {
    pub const fn new(argument: &'a str) -> Self {
        Self { argument }
    }
}

impl fmt::Display for DependencyArg<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.argument)
    }
}

/// Plain-text USE flag display; terminal color remains a presentation concern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UseFlagDisplay<'a> {
    name: &'a str,
    enabled: bool,
    forced: bool,
}

impl<'a> UseFlagDisplay<'a> {
    pub const fn new(name: &'a str, enabled: bool, forced: bool) -> Self {
        Self {
            name,
            enabled,
            forced,
        }
    }
}

impl fmt::Display for UseFlagDisplay<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.forced {
            formatter.write_str("(")?;
        }
        if !self.enabled {
            formatter.write_str("-")?;
        }
        formatter.write_str(self.name)?;
        if self.forced {
            formatter.write_str(")")?;
        }
        Ok(())
    }
}
