//! Errors with context: the part of `anyhow` Citrus uses, on std alone.
//!
//! `Error` holds any `std::error::Error` (or a message) and the contexts
//! added on the way up. Output is anyhow's: `{}` is the outermost message,
//! `{:#}` the chain joined by `: `, `{:?}` the message and a "Caused by:" list.

use std::error::Error as StdError;
use std::fmt::{self, Debug, Display};

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub struct Error(Box<dyn StdError + Send + Sync + 'static>);

/// A message as an error without a source.
struct Message<M>(M);

impl<M: Display> Display for Message<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<M: Display> Debug for Message<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<M: Display> StdError for Message<M> {}

/// A context over the error it explains.
struct Contextual<C> {
    context: C,
    source: Box<dyn StdError + Send + Sync + 'static>,
}

impl<C: Display> Display for Contextual<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.context.fmt(f)
    }
}

impl<C: Display> Debug for Contextual<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.context.fmt(f)
    }
}

impl<C: Display> StdError for Contextual<C> {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&*self.source)
    }
}

impl Error {
    pub fn msg<M: Display + Debug + Send + Sync + 'static>(message: M) -> Error {
        Error(Box::new(Message(message)))
    }

    /// `context` over this error.
    pub fn context<C: Display + Send + Sync + 'static>(self, context: C) -> Error {
        Error(Box::new(Contextual {
            context,
            source: self.0,
        }))
    }

    /// This error and its causes, outermost first.
    pub fn chain(&self) -> impl Iterator<Item = &(dyn StdError + 'static)> {
        let first: &(dyn StdError + 'static) = &*self.0;
        std::iter::successors(Some(first), |&error| error.source())
    }

    /// The first error of type `E` in the chain.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn downcast_ref<E: StdError + 'static>(&self) -> Option<&E> {
        self.chain().find_map(|error| error.downcast_ref::<E>())
    }
}

impl<E: StdError + Send + Sync + 'static> From<E> for Error {
    fn from(error: E) -> Error {
        Error(Box::new(error))
    }
}

/// For APIs that take a boxed std error (`io::Error::other`).
impl From<Error> for Box<dyn StdError + Send + Sync + 'static> {
    fn from(error: Error) -> Self {
        error.0
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)?;
        if f.alternate() {
            for cause in self.chain().skip(1) {
                write!(f, ": {cause}")?;
            }
        }
        Ok(())
    }
}

impl Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            return Debug::fmt(&self.0, f);
        }
        write!(f, "{}", self.0)?;
        let causes: Vec<_> = self.chain().skip(1).collect();
        if !causes.is_empty() {
            write!(f, "\n\nCaused by:")?;
            for (i, cause) in causes.iter().enumerate() {
                if causes.len() > 1 {
                    write!(f, "\n{i: >5}: ")?;
                } else {
                    write!(f, "\n    ")?;
                }
                // Indent continuation lines under the first.
                let text = cause.to_string();
                let indent = if causes.len() > 1 { "       " } else { "    " };
                write!(f, "{}", text.replace('\n', &format!("\n{indent}")))?;
            }
        }
        Ok(())
    }
}

mod private {
    /// What `.context()` accepts on a `Result`: std errors and `Error`.
    pub trait IntoChain {
        fn into_chain(self) -> super::Error;
    }
}

impl<E: StdError + Send + Sync + 'static> private::IntoChain for E {
    fn into_chain(self) -> Error {
        Error::from(self)
    }
}

impl private::IntoChain for Error {
    fn into_chain(self) -> Error {
        self
    }
}

pub trait Context<T> {
    fn context<C: Display + Send + Sync + 'static>(self, context: C) -> Result<T>;
    fn with_context<C: Display + Send + Sync + 'static, F: FnOnce() -> C>(self, f: F) -> Result<T>;
}

impl<T, E: private::IntoChain> Context<T> for std::result::Result<T, E> {
    fn context<C: Display + Send + Sync + 'static>(self, context: C) -> Result<T> {
        self.map_err(|error| error.into_chain().context(context))
    }
    fn with_context<C: Display + Send + Sync + 'static, F: FnOnce() -> C>(self, f: F) -> Result<T> {
        self.map_err(|error| error.into_chain().context(f()))
    }
}

impl<T> Context<T> for Option<T> {
    fn context<C: Display + Send + Sync + 'static>(self, context: C) -> Result<T> {
        self.ok_or_else(|| Error::msg(Shown(context)))
    }
    fn with_context<C: Display + Send + Sync + 'static, F: FnOnce() -> C>(self, f: F) -> Result<T> {
        self.ok_or_else(|| Error::msg(Shown(f())))
    }
}

/// A Display-only context used as a message.
struct Shown<C>(C);

impl<C: Display> Display for Shown<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<C: Display> Debug for Shown<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// What `anyhow!(value)` accepts alone: a message or an `Error`.
pub trait IntoError {
    fn into_error(self) -> Error;
}

impl IntoError for Error {
    fn into_error(self) -> Error {
        self
    }
}

impl IntoError for String {
    fn into_error(self) -> Error {
        Error::msg(self)
    }
}

impl IntoError for &'static str {
    fn into_error(self) -> Error {
        Error::msg(self)
    }
}

/// An `Error` from a format string, or from a message or `Error` value.
macro_rules! anyhow {
    ($msg:literal $(,)?) => {
        $crate::error::Error::msg(::std::format!($msg))
    };
    ($err:expr $(,)?) => {
        $crate::error::IntoError::into_error($err)
    };
    ($fmt:expr, $($arg:tt)*) => {
        $crate::error::Error::msg(::std::format!($fmt, $($arg)*))
    };
}

/// Return early with an `anyhow!` error.
macro_rules! bail {
    ($($arg:tt)+) => {
        return ::std::result::Result::Err($crate::error::anyhow!($($arg)+))
    };
}

/// `bail!` unless the condition holds.
macro_rules! ensure {
    ($cond:expr $(,)?) => {
        if !$cond {
            $crate::error::bail!(::std::concat!("Condition failed: `", ::std::stringify!($cond), "`"))
        }
    };
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            $crate::error::bail!($($arg)+)
        }
    };
}

pub(crate) use {anyhow, bail, ensure};

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Low;
    impl Display for Low {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("low\nsecond line")
        }
    }
    impl StdError for Low {}

    fn failing() -> Result<()> {
        Err(Low).context("middle").context(String::from("top"))
    }

    #[test]
    fn formats_like_anyhow() {
        let error = failing().unwrap_err();
        assert_eq!(format!("{error}"), "top");
        assert_eq!(format!("{error:#}"), "top: middle: low\nsecond line");
        assert_eq!(
            format!("{error:?}"),
            "top\n\nCaused by:\n    0: middle\n    1: low\n       second line"
        );
        assert!(error.downcast_ref::<Low>().is_some());
        let one = Error::from(Low).context("only");
        assert_eq!(
            format!("{one:?}"),
            "only\n\nCaused by:\n    low\n    second line"
        );
        assert_eq!(format!("{:?}", anyhow!("plain {}", 1)), "plain 1");
    }

    #[test]
    fn macros_and_options() {
        fn early(n: i32) -> Result<i32> {
            ensure!(n > 0, "not positive: {n}");
            ensure!(n < 10);
            if n == 5 {
                bail!(anyhow!("five"));
            }
            if n == 6 {
                bail!(String::from("six"));
            }
            Ok(n)
        }
        assert_eq!(early(1).unwrap(), 1);
        assert_eq!(early(-1).unwrap_err().to_string(), "not positive: -1");
        assert_eq!(
            early(11).unwrap_err().to_string(),
            "Condition failed: `n < 10`"
        );
        assert_eq!(early(5).unwrap_err().to_string(), "five");
        assert_eq!(early(6).unwrap_err().to_string(), "six");
        let missing: Option<u8> = None;
        assert_eq!(
            missing.context("none here").unwrap_err().to_string(),
            "none here"
        );
        let io: std::result::Result<(), std::io::Error> = Err(std::io::Error::other("disk"));
        assert_eq!(
            format!("{:#}", io.with_context(|| "reading").unwrap_err()),
            "reading: disk"
        );
    }
}
