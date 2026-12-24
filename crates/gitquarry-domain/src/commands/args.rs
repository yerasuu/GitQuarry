//! The arguments of a command with many subcommands. Everything a subcommand
//! doesn't take is refused rather than ignored, and never quoted back: it may
//! be a password someone thought could go there.

use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::entities::Visibility;
use std::path::PathBuf;

/// What a subcommand takes besides `--bucket NAME`, which all do.
#[derive(Default)]
pub struct Shape {
    /// The arguments that are not flags, by name, all required.
    pub values: &'static [&'static str],
    /// Flags with a value.
    pub options: &'static [&'static str],
    /// Flags without one.
    pub switches: &'static [&'static str],
}

pub struct Args {
    values: std::vec::IntoIter<String>,
    flags: Vec<(String, Option<String>)>,
}

impl Args {
    /// # Errors
    ///
    /// Anything `shape` doesn't list, a value missing, or a flag given twice;
    /// `usage` ends the message.
    pub fn parse(rest: &[String], shape: &Shape, usage: &str) -> Result<Self> {
        let mut values = Vec::with_capacity(shape.values.len());
        let mut flags: Vec<(String, Option<String>)> = Vec::new();
        let mut it = rest.iter();
        while let Some(arg) = it.next() {
            if !arg.starts_with('-') {
                ensure!(values.len() < shape.values.len(), "one argument too many\n\n{usage}");
                values.push(arg.clone());
                continue;
            }
            let value = if arg == "--bucket" || shape.options.contains(&arg.as_str()) {
                Some(it.next().with_context(|| format!("{arg} needs a value"))?.clone())
            } else if shape.switches.contains(&arg.as_str()) {
                None
            } else {
                let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
                bail!("unexpected argument: {name}\n\n{usage}");
            };
            ensure!(
                !flags.iter().any(|(given, _)| given == arg),
                "{arg} is given twice\n\n{usage}"
            );
            flags.push((arg.clone(), value));
        }
        if let Some(missing) = shape.values.get(values.len()) {
            bail!("missing {missing}\n\n{usage}");
        }
        Ok(Self {
            values: values.into_iter(),
            flags,
        })
    }

    /// The next argument that isn't a flag, in the order of [`Shape::values`].
    ///
    /// # Errors
    ///
    /// More were asked for than the shape has.
    pub fn value(&mut self) -> Result<String> {
        self.values.next().context("this subcommand has no such argument")
    }

    /// What `option` was given, if it was.
    pub fn option(&mut self, option: &str) -> Option<String> {
        let at = self.flags.iter().position(|(name, _)| name == option)?;
        self.flags.swap_remove(at).1
    }

    /// [`Self::option`] for a setting that an empty value clears.
    pub fn setting(&mut self, option: &str) -> Option<Option<String>> {
        self.option(option).map(|value| cleared_if_empty(&value))
    }

    /// [`Self::option`] for one that is `on` or `off`.
    ///
    /// # Errors
    ///
    /// Any other value.
    pub fn on_off(&mut self, option: &str) -> Result<Option<bool>> {
        self.option(option)
            .map(|value| on_off(&value).with_context(|| option.to_string()))
            .transpose()
    }

    pub fn path(&mut self, option: &str) -> Option<PathBuf> {
        self.option(option).map(PathBuf::from)
    }

    pub fn switch(&self, switch: &str) -> bool {
        self.flags.iter().any(|(name, _)| name == switch)
    }

    /// Whether a flag was given that nothing has asked for yet.
    pub fn has_more(&self) -> bool {
        !self.flags.is_empty()
    }

    pub fn bucket(&mut self) -> Option<String> {
        self.option("--bucket")
    }
}

/// `None` for a value that is empty once trimmed.
pub fn cleared_if_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// # Errors
///
/// Anything but `on` and `off`.
pub fn on_off(value: &str) -> Result<bool> {
    match value {
        "on" => Ok(true),
        "off" => Ok(false),
        other => bail!("'{other}' is neither on nor off"),
    }
}

/// How [`on_off`] is written back.
pub fn shown_on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

/// # Errors
///
/// A name that is none of the five tiers.
pub fn permission(value: &str) -> Result<Permission> {
    Ok(match value {
        "guest" => Permission::Guest,
        "reporter" => Permission::Reporter,
        "developer" => Permission::Developer,
        "maintainer" => Permission::Maintainer,
        "owner" => Permission::Owner,
        other => bail!("invalid permission '{other}' (guest, reporter, developer, maintainer or owner)"),
    })
}

/// [`permission`], or `None` for `none`: a grant taken away.
///
/// # Errors
///
/// As [`permission`].
pub fn permission_or_none(value: &str) -> Result<Option<Permission>> {
    match value {
        "none" => Ok(None),
        tier => permission(tier).map(Some),
    }
}

/// How [`permission`] is written back.
pub fn permission_name(permission: Permission) -> &'static str {
    match permission {
        Permission::Guest => "guest",
        Permission::Reporter => "reporter",
        Permission::Developer => "developer",
        Permission::Maintainer => "maintainer",
        Permission::Owner => "owner",
    }
}

/// # Errors
///
/// A name that is none of the four.
pub fn visibility(value: &str) -> Result<Visibility> {
    Ok(match value {
        "public" => Visibility::Public,
        "limited" => Visibility::Limited,
        "private" => Visibility::Private,
        "unlisted" => Visibility::Unlisted,
        _ => bail!("visibility: expected public, limited, private or unlisted, got {value:?}"),
    })
}
