//! The flags of a task: `--name value` and `--switch`.

use std::collections::BTreeMap;
use std::str::FromStr;

/// Whether a flag takes a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `--skip-build`
    Switch,
    /// `--instance <name>`
    Value,
}

/// The flags given to one task.
#[derive(Debug, PartialEq, Eq)]
pub struct Flags {
    task: &'static str,
    given: BTreeMap<&'static str, String>,
}

impl Flags {
    /// Reads `args` against the flags the task `task` `accepts`.
    pub fn parse(
        task: &'static str,
        accepts: &[(&'static str, Kind)],
        args: impl IntoIterator<Item = String>,
    ) -> Result<Self, String> {
        let mut args = args.into_iter();
        let mut given = BTreeMap::new();
        while let Some(argument) = args.next() {
            let Some((name, kind)) = accepts.iter().find(|(name, _)| *name == argument) else {
                let known: Vec<&str> = accepts.iter().map(|(name, _)| *name).collect();
                let known = if known.is_empty() {
                    "no arguments".to_owned()
                } else {
                    format!("one of {}", known.join(", "))
                };
                return Err(format!("({task}): expected {known} | received: {argument:?}"));
            };
            let value = match kind {
                Kind::Switch => String::new(),
                Kind::Value => args.next().ok_or_else(|| {
                    format!("({task}): expected a value after {name} | received: end of arguments")
                })?,
            };
            if given.insert(*name, value).is_some() {
                return Err(format!("({task}): expected {name} once | received: it twice"));
            }
        }
        Ok(Self { task, given })
    }

    /// Whether `name` was given.
    pub fn has(&self, name: &str) -> bool {
        self.given.contains_key(name)
    }

    /// The value of `name`, when it was given.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.given.get(name).map(String::as_str)
    }

    /// The value of `name`, which the task can't do without.
    pub fn required(&self, name: &str) -> Result<&str, String> {
        self.value(name).filter(|value| !value.is_empty()).ok_or_else(|| {
            format!("({}): expected {name} with a value | received: none", self.task)
        })
    }

    /// The comma-separated values of `name`, or `default`.
    pub fn list(&self, name: &str, default: &[&str]) -> Vec<String> {
        match self.value(name) {
            Some(value) => value.split(',').map(|item| item.trim().to_owned()).collect(),
            None => default.iter().map(|item| (*item).to_owned()).collect(),
        }
    }

    /// The number `name` was given as, when it was given.
    pub fn number<T: FromStr>(&self, name: &str) -> Result<Option<T>, String> {
        self.value(name)
            .map(|value| {
                value.parse().map_err(|_| {
                    format!("({}): expected a number after {name} | received: {value:?}", self.task)
                })
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCEPTS: &[(&str, Kind)] = &[("--dir", Kind::Value), ("--force", Kind::Switch)];

    fn parse(args: &[&str]) -> Result<Flags, String> {
        Flags::parse("task", ACCEPTS, args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn values_and_switches_are_read_in_any_order() {
        let flags = parse(&["--force", "--dir", "out"]).unwrap();
        assert!(flags.has("--force"));
        assert_eq!(flags.value("--dir"), Some("out"));
        let none = parse(&[]).unwrap();
        assert!(!none.has("--force"));
        assert_eq!(none.value("--dir"), None);
    }

    #[test]
    fn what_is_wrong_is_named() {
        assert_eq!(
            parse(&["--dir"]).unwrap_err(),
            "(task): expected a value after --dir | received: end of arguments"
        );
        assert_eq!(
            parse(&["--fast"]).unwrap_err(),
            "(task): expected one of --dir, --force | received: \"--fast\""
        );
        assert_eq!(
            parse(&["--force", "--force"]).unwrap_err(),
            "(task): expected --force once | received: it twice"
        );
        assert_eq!(
            Flags::parse("bare", &[], ["x".to_owned()]).unwrap_err(),
            "(bare): expected no arguments | received: \"x\""
        );
    }

    #[test]
    fn required_values_lists_and_numbers() {
        let flags = parse(&["--dir", "a, b"]).unwrap();
        assert_eq!(flags.required("--dir"), Ok("a, b"));
        assert_eq!(flags.list("--dir", &["x"]), ["a", "b"]);
        assert_eq!(flags.list("--other", &["x", "y"]), ["x", "y"]);
        assert_eq!(
            flags.number::<u32>("--dir").unwrap_err(),
            "(task): expected a number after --dir | received: \"a, b\""
        );
        assert_eq!(parse(&["--dir", "7"]).unwrap().number("--dir"), Ok(Some(7u32)));
        assert_eq!(flags.number::<u32>("--other"), Ok(None));
        let empty = "(task): expected --dir with a value | received: none";
        assert_eq!(parse(&["--dir", ""]).unwrap().required("--dir").unwrap_err(), empty);
        assert_eq!(parse(&[]).unwrap().required("--dir").unwrap_err(), empty);
    }
}
