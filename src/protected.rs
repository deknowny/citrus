//! What no cleanup on this machine may delete: `~/.config/citrus/protected-paths`.
//!
//! One line is a path from the home directory; `*` and `?` match within one
//! name. Everything inside a listed path is protected, and so is every directory
//! above it. `simulator <name>` protects a simulator by its name. The machine's
//! own disk guards read the same file, so the list is kept once.
//!
//! 23.12 a guard took saved device states for an idle cache and deleted the login
//! of a test account. Without a readable list nothing may be deleted: callers get
//! an error, not an empty list.

use crate::error::{Context, Result, bail};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Default)]
pub struct Protected {
    /// Name patterns from the root down, lower case.
    paths: Vec<Vec<String>>,
    simulators: Vec<String>,
}

/// Names from the root down. Lower case: the Mac's disk does not tell
/// `Device-States` from `device-states`.
fn names(path: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => found.push(name.to_string_lossy().to_lowercase()),
            Component::ParentDir => {
                found.pop();
            }
            _ => {}
        }
    }
    found
}

fn matches(pattern: &[char], name: &[char]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some(('*', rest)) => (0..=name.len()).any(|skip| matches(rest, &name[skip..])),
        Some(('?', rest)) => !name.is_empty() && matches(rest, &name[1..]),
        Some((want, rest)) => name.first() == Some(want) && matches(rest, &name[1..]),
    }
}

fn name_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    matches(&pattern, &name)
}

impl Protected {
    /// The list of this machine; an error when it cannot be read.
    pub fn load() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .context("HOME is not set")?;
        let list = home.join(".config/citrus/protected-paths");
        let text = std::fs::read_to_string(&list)
            .with_context(|| format!("the list of protected paths {}", list.display()))?;
        Self::parse(&text, &home)
    }

    pub fn parse(text: &str, home: &Path) -> Result<Self> {
        let mut found = Self::default();
        let mut homes = vec![home.to_path_buf()];
        homes.extend(home.canonicalize().ok().filter(|real| real != home));
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.contains('[') {
                // The guards read it as a set of characters: do not guess here.
                bail!("protected paths: `[` is not supported: {line}");
            }
            if let Some(name) = line.strip_prefix("simulator ") {
                found.simulators.push(name.trim().to_owned());
                continue;
            }
            let line = line.strip_prefix("~/").unwrap_or(line);
            // An absolute line replaces the home directory in the join.
            found
                .paths
                .extend(homes.iter().map(|home| names(&home.join(line))));
        }
        Ok(found)
    }

    /// A protected path, anything inside it, or a directory above it.
    pub fn covers(&self, path: &Path) -> bool {
        let mut forms = vec![names(path)];
        forms.extend(path.canonicalize().ok().map(|real| names(&real)));
        forms.iter().any(|form| {
            self.paths.iter().any(|rule| {
                rule.iter()
                    .zip(form)
                    .all(|(pattern, name)| name_matches(pattern, name))
            })
        })
    }

    pub fn simulator(&self, name: &str) -> bool {
        self.simulators
            .iter()
            .any(|pattern| name_matches(pattern, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "# logins\n\n.cache/citrus/device-states\n\
                        .android/avd/*/snapshots\n.android/avd/*/*.qcow2\nsimulator citrus-*\n";

    fn list() -> Protected {
        Protected::parse(LIST, Path::new("/home/me")).unwrap()
    }

    #[test]
    fn a_listed_path_its_contents_and_its_parents_are_protected() {
        let list = list();
        for path in [
            "/home/me/.cache/citrus/device-states",
            "/home/me/.cache/citrus/device-states/iphone/login/data",
            "/home/me/.cache/citrus/Device-States/iphone",
            "/home/me/.cache/citrus/x/../device-states",
            "/home/me/.cache/citrus",
            "/home/me",
            "/home/me/.android/avd/citrus-android-1.avd/snapshots/login",
            "/home/me/.android/avd/citrus-android-1.avd",
            "/home/me/.android/avd/citrus-android-1.avd/userdata-qemu.img.qcow2",
        ] {
            assert!(list.covers(Path::new(path)), "{path}");
        }
        for path in [
            "/home/me/.cache/citrus/agent",
            "/home/me/.cache/citrus/device-states-old",
            "/home/me/.android/avd/citrus-android-1.avd/cache.img",
            "/home/you/.cache/citrus/device-states",
        ] {
            assert!(!list.covers(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn simulators_are_protected_by_name() {
        let list = list();
        assert!(list.simulator("citrus-iphone-1"));
        assert!(!list.simulator("Preview-A-1712"));
    }

    #[test]
    fn a_line_that_would_be_misread_is_an_error() {
        assert!(Protected::parse("a/[bc]/d", Path::new("/home/me")).is_err());
    }
}
