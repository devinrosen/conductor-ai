//! The watch modes (#3999): what each one lets an agent do, the built-in `off`, `day` and
//! `night`, the owner's `[queue.watch_modes.<name>]` tables, and the current mode in the
//! database.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{ConductorError, Result};
use crate::pipeline::queue_config::{parse_duration, DURATION_PATTERN};

/// The kinds of gate a mode may let an agent answer.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    /// A plan's approval.
    Plan,
    /// An iterate-pr review stop or pushback.
    ReviewStop,
    /// A review withheld because the PR changes the pipeline: a merge's sign-off.
    Pipeline,
    /// A merge gate, or a review stop, for removed or changed tests.
    RemovedTests,
}

impl GateKind {
    /// Every kind, in order.
    pub const ALL: [GateKind; 4] = [
        GateKind::Plan,
        GateKind::ReviewStop,
        GateKind::Pipeline,
        GateKind::RemovedTests,
    ];

    /// Its name, as the config writes it.
    pub fn name(self) -> &'static str {
        match self {
            GateKind::Plan => "plan",
            GateKind::ReviewStop => "review_stop",
            GateKind::Pipeline => "pipeline",
            GateKind::RemovedTests => "removed_tests",
        }
    }
}

impl fmt::Display for GateKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// How far an agent may go with fixes (#4629): how many `queue fixing` marks it may set on an
/// item since it was queued, and the longest one lasts. Both parts, always: no fixes at all is no
/// `Fixes`. The parts are checked when they are made, so `attempts` is 1 or more and `longest` a
/// minute or more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Fixes {
    /// How many `queue fixing` marks an agent may set on an item since it was queued: 1 or more.
    #[cfg_attr(feature = "openapi", schema(minimum = 1))]
    attempts: u32,
    /// The longest a mark an agent sets lasts: a duration of a minute or more, `"1h"` or `"30m"`.
    #[cfg_attr(feature = "openapi", schema(value_type = String, example = "1h"))]
    longest: Duration,
}

/// The shortest `longest` of [`Fixes`].
pub const MIN_FIX_LONGEST: Duration = Duration::from_secs(60);

/// The names of the parts of `fixes`.
const FIX_PARTS: [&str; 2] = ["attempts", "longest"];

impl Fixes {
    /// One fix of an hour: `night`'s.
    const ONE_OF_AN_HOUR: Fixes = Fixes {
        attempts: 1,
        longest: Duration::from_secs(3600),
    };

    /// Both parts, checked: `attempts` 1 or more, `longest` a minute or more. The error names
    /// the part.
    pub fn new(attempts: u32, longest: Duration) -> std::result::Result<Fixes, String> {
        Fixes::checked(i64::from(attempts), longest, None)
    }

    /// The checks of [`Fixes::new`], on an `attempts` that a file may write as less than 0.
    fn checked(
        attempts: i64,
        longest: Duration,
        written: Option<&str>,
    ) -> std::result::Result<Fixes, String> {
        if attempts < 1 {
            return Err(format!(
                "`fixes`: `attempts` must be 1 or more, not {attempts}; `fixes = \"none\"` \
                 allows no fixes"
            ));
        }
        let attempts = u32::try_from(attempts)
            .map_err(|_| format!("`fixes`: `attempts` is too large: {attempts}"))?;
        if longest < MIN_FIX_LONGEST {
            // A file's own text, so "0m" is not answered with "0s".
            let shown = written.map_or_else(|| duration_text(longest), str::to_string);
            return Err(format!(
                "`fixes`: `longest` must be a minute or more, not \"{shown}\"; `fixes = \"none\"` \
                 allows no fixes"
            ));
        }
        Ok(Fixes { attempts, longest })
    }

    /// How many marks an agent may set on an item since it was queued.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// The longest a mark an agent sets lasts.
    pub fn longest(&self) -> Duration {
        self.longest
    }

    /// The value of `fixes` as a file writes it, a table of both parts. The error names the
    /// part that is missing, unknown or wrong.
    pub(crate) fn from_value(value: &toml::Value) -> std::result::Result<Fixes, String> {
        let Some(table) = value.as_table() else {
            return Err(not_a_fixes_value(value));
        };
        if let Some(key) = table.keys().find(|k| !FIX_PARTS.contains(&k.as_str())) {
            return Err(format!(
                "`fixes`: unknown part `{key}`; the parts are `attempts` and `longest`"
            ));
        }
        let part = |name: &str| {
            table.get(name).ok_or_else(|| {
                format!("`fixes` needs `attempts` and `longest`; `{name}` is missing")
            })
        };
        let attempts = match part("attempts")? {
            toml::Value::Integer(n) => *n,
            other => {
                return Err(format!(
                    "`fixes`: `attempts` must be a whole number of 1 or more, not {other}"
                ))
            }
        };
        let mut written = None;
        let longest = match part("longest")? {
            toml::Value::String(text) => {
                written = Some(text.as_str());
                parse_duration(text).ok_or_else(|| {
                    format!(
                        "`fixes`: `longest` must be a duration such as \"1h\" or \"30m\", \
                         not \"{text}\""
                    )
                })?
            }
            other => {
                return Err(format!(
                    "`fixes`: `longest` must be a duration such as \"1h\" or \"30m\", not \
                     {other}"
                ))
            }
        };
        Fixes::checked(attempts, longest, written)
    }

    /// "1 fix of 1h", "2 fixes of 30m".
    fn summary(&self) -> String {
        let fixes = if self.attempts == 1 { "fix" } else { "fixes" };
        format!(
            "{} {fixes} of {}",
            self.attempts,
            duration_text(self.longest)
        )
    }
}

/// The refusal of a value of `fixes` that is neither `"none"` nor a table.
fn not_a_fixes_value(value: &toml::Value) -> String {
    format!(
        "`fixes` must be \"none\" or a table such as {{ attempts = 1, longest = \"1h\" }}, not \
         {value}"
    )
}

/// `fixes` in a file (#4629): `"none"`, `None`, or a table of both parts.
pub(crate) fn fixes_setting_from_value(
    value: &toml::Value,
) -> std::result::Result<Option<Fixes>, String> {
    match value {
        toml::Value::String(text) if text == "none" => Ok(None),
        toml::Value::Table(_) => Fixes::from_value(value).map(Some),
        other => Err(not_a_fixes_value(other)),
    }
}

/// A duration as `longest` writes it: in the largest whole unit, `"1h"`, `"90m"`, `"45s"`.
pub fn duration_text(d: Duration) -> String {
    let secs = d.as_secs();
    if secs > 0 && secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else if secs > 0 && secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

impl Serialize for Fixes {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut out = s.serialize_struct("Fixes", 2)?;
        out.serialize_field("attempts", &self.attempts)?;
        out.serialize_field("longest", &duration_text(self.longest))?;
        out.end()
    }
}

impl<'de> Deserialize<'de> for Fixes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let value = toml::Value::deserialize(d)?;
        Fixes::from_value(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Fixes {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Fixes".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "How far an agent may go with fixes: both parts are needed.",
            "type": "object",
            "properties": {
                "attempts": {
                    "description": "How many `queue fixing` marks an agent may set on an item \
                                    since it was queued: 1 or more.",
                    "type": "integer",
                    "minimum": 1,
                    "maximum": u32::MAX,
                },
                "longest": {
                    "description": "The longest a mark an agent sets lasts: a duration of a \
                                    minute or more, such as \"1h\" or \"30m\".",
                    "type": "string",
                    "pattern": DURATION_PATTERN,
                },
            },
            "required": ["attempts", "longest"],
            "additionalProperties": false,
        })
    }
}

/// The schema of `fixes` in a file: `"none"`, or a table of both parts.
pub struct FixesSetting;

impl JsonSchema for FixesSetting {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "FixesSetting".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let fixes = generator.subschema_for::<Fixes>();
        schemars::json_schema!({
            "anyOf": [
                {
                    "description": "No fixes: an agent may not mark an item as being fixed.",
                    "type": "string",
                    "enum": ["none"],
                },
                fixes,
            ],
        })
    }
}

/// `fixes` of a table, as serde reads and writes it: left out (`None`), `"none"` (`Some(None)`),
/// or both parts.
pub(crate) mod fixes_setting {
    use super::{fixes_setting_from_value, Fixes};
    use serde::{Deserialize, Serialize};

    pub fn serialize<S: serde::Serializer>(
        value: &Option<Option<Fixes>>,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match value {
            None => s.serialize_none(),
            Some(None) => s.serialize_str("none"),
            Some(Some(fixes)) => fixes.serialize(s),
        }
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Option<Option<Fixes>>, D::Error> {
        let value = toml::Value::deserialize(d)?;
        fixes_setting_from_value(&value)
            .map(Some)
            .map_err(serde::de::Error::custom)
    }
}

/// What a mode, or a repo's policy, lets an agent do.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Limits {
    /// `queue recheck`.
    pub answer_holds: bool,
    /// The kinds of gate an agent may approve or reject.
    #[cfg_attr(feature = "openapi", schema(value_type = Vec<GateKind>))]
    pub answer_gates: BTreeSet<GateKind>,
    /// `queue retry`.
    pub retry: bool,
    /// How many `queue fixing` marks an agent may set on an item since it was queued, and the
    /// longest one lasts. `null` when an agent may not mark an item as being fixed.
    pub fixes: Option<Fixes>,
    /// The most an item's runs may cost while the mode lasts; none when unset.
    pub cost_cap_usd: Option<f64>,
}

impl Limits {
    /// `off`: nothing.
    pub fn off() -> Limits {
        Limits::default()
    }

    /// `day`: holds and retries, no gates, no fixing, a cap of $20.
    pub fn day() -> Limits {
        Limits {
            answer_holds: true,
            answer_gates: BTreeSet::new(),
            retry: true,
            fixes: None,
            cost_cap_usd: Some(20.0),
        }
    }

    /// `night`: `day`, with every kind of gate and one fix of an hour.
    pub fn night() -> Limits {
        Limits {
            answer_gates: GateKind::ALL.into_iter().collect(),
            fixes: Some(Fixes::ONE_OF_AN_HOUR),
            ..Limits::day()
        }
    }

    /// These limits with `over`'s keys on top.
    pub fn with(mut self, over: &ModeOverride) -> Limits {
        // Destructured without `..`, so a key added to `ModeOverride` doesn't compile until it is
        // handled here.
        let ModeOverride {
            answer_holds,
            answer_gates,
            retry,
            fixes,
            cost_cap_usd,
        } = over;
        if let Some(v) = answer_holds {
            self.answer_holds = *v;
        }
        if let Some(v) = answer_gates {
            self.answer_gates = v.iter().copied().collect();
        }
        if let Some(v) = retry {
            self.retry = *v;
        }
        if let Some(v) = fixes {
            self.fixes = *v;
        }
        if let Some(v) = cost_cap_usd {
            self.cost_cap_usd = Some(*v);
        }
        self
    }

    /// The stricter of these and `other`, key by key: false over true, the kinds both allow, no
    /// fixes when either has none, else the lower of each part. A cap that only one of them has
    /// is kept.
    pub fn stricter(&self, other: &Limits) -> Limits {
        Limits {
            answer_holds: self.answer_holds && other.answer_holds,
            answer_gates: self
                .answer_gates
                .intersection(&other.answer_gates)
                .copied()
                .collect(),
            retry: self.retry && other.retry,
            fixes: match (self.fixes, other.fixes) {
                (Some(a), Some(b)) => Some(Fixes {
                    attempts: a.attempts.min(b.attempts),
                    longest: a.longest.min(b.longest),
                }),
                _ => None,
            },
            cost_cap_usd: match (self.cost_cap_usd, other.cost_cap_usd) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }

    /// What they allow, in a few words: "holds; gates plan, review_stop; retry; 1 fix of 1h; cap
    /// $20.00", or "nothing".
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.answer_holds {
            parts.push("holds".to_string());
        }
        if !self.answer_gates.is_empty() {
            let kinds: Vec<&str> = self.answer_gates.iter().map(|k| k.name()).collect();
            parts.push(format!("gates {}", kinds.join(", ")));
        }
        if self.retry {
            parts.push("retry".to_string());
        }
        if let Some(fixes) = &self.fixes {
            parts.push(fixes.summary());
        }
        let allowed = if parts.is_empty() {
            "nothing".to_string()
        } else {
            parts.join("; ")
        };
        match self.cost_cap_usd {
            Some(cap) => format!("{allowed}; cap ${cap:.2}"),
            None => allowed,
        }
    }
}

/// A table of keys, each optional: `[queue.watch_modes.<name>]` in config.toml, or `[queue.agent]`
/// in a repo's pipeline.toml. A key left out keeps the value it is laid over.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModeOverride {
    /// Whether an agent may let a held item go on (`queue recheck`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_holds: Option<bool>,
    /// The kinds of gate an agent may approve or reject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_gates: Option<Vec<GateKind>>,
    /// Whether an agent may start a failed item again (`queue retry`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<bool>,
    /// How far an agent may go with fixes: `"none"`, or `{ attempts = 1, longest = "1h" }`, how
    /// many `queue fixing` marks it may set on an item since it was queued and the longest one
    /// lasts. Both parts are needed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "fixes_setting"
    )]
    #[schemars(with = "FixesSetting")]
    pub fixes: Option<Option<Fixes>>,
    /// The most an item's runs may cost while the mode lasts, in US dollars, above 0; no cap
    /// when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("exclusiveMinimum" = 0))]
    pub cost_cap_usd: Option<f64>,
}

/// A cap is checked to be a finite number when it is read, so it is never NaN.
impl Eq for ModeOverride {}

/// What a person is told of while a mode is in force (#4473): `notify` in
/// `[queue.watch_modes.<name>]`, a key of the machine's modes only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum NotifyMode {
    /// What is not in an agent's hands. The default, in every built-in mode.
    #[default]
    Unhandled,
    /// Every request, at once.
    All,
    /// Nothing; when the mode ends, one notice says how many requests wait.
    None,
}

impl NotifyMode {
    /// Every value, in order.
    pub const ALL: [NotifyMode; 3] = [NotifyMode::Unhandled, NotifyMode::All, NotifyMode::None];

    /// Its name, as the config writes it.
    pub fn name(self) -> &'static str {
        match self {
            NotifyMode::Unhandled => "unhandled",
            NotifyMode::All => "all",
            NotifyMode::None => "none",
        }
    }

    /// The value named `name`.
    pub fn parse(name: &str) -> Option<NotifyMode> {
        NotifyMode::ALL.into_iter().find(|m| m.name() == name)
    }
}

impl fmt::Display for NotifyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// `[queue.watch_modes.<name>]` in config.toml: the keys of a [`ModeOverride`], and `notify`,
/// which a repo's `[queue.agent]` doesn't have (#4473).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WatchModeTable {
    /// Whether an agent may let a held item go on (`queue recheck`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_holds: Option<bool>,
    /// The kinds of gate an agent may approve or reject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_gates: Option<Vec<GateKind>>,
    /// Whether an agent may start a failed item again (`queue retry`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<bool>,
    /// How far an agent may go with fixes: `"none"`, or `{ attempts = 1, longest = "1h" }`, how
    /// many `queue fixing` marks it may set on an item since it was queued and the longest one
    /// lasts. Both parts are needed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "fixes_setting"
    )]
    #[schemars(with = "FixesSetting")]
    pub fixes: Option<Option<Fixes>>,
    /// The most an item's runs may cost while the mode lasts, in US dollars, above 0; no cap
    /// when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("exclusiveMinimum" = 0))]
    pub cost_cap_usd: Option<f64>,
    /// What a person is told of while the mode is in force; `unhandled` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<NotifyMode>,
    /// The old names of `fixes` the table had (#4629), read as `fixes`, for `queue watch-mode`
    /// to name. Not a key.
    #[serde(skip)]
    pub old_keys: Vec<&'static str>,
}

/// A cap is checked to be a finite number when it is read, so it is never NaN.
impl Eq for WatchModeTable {}

impl WatchModeTable {
    /// The mode's keys of what an agent may do, and its `notify`.
    pub fn split(&self) -> (ModeOverride, Option<NotifyMode>) {
        // Destructured without `..`, so a key added here doesn't compile until it is handled.
        let WatchModeTable {
            answer_holds,
            answer_gates,
            retry,
            fixes,
            cost_cap_usd,
            notify,
            old_keys: _,
        } = self.clone();
        (
            ModeOverride {
                answer_holds,
                answer_gates,
                retry,
                fixes,
                cost_cap_usd,
            },
            notify,
        )
    }
}

impl From<ModeOverride> for WatchModeTable {
    fn from(over: ModeOverride) -> Self {
        let ModeOverride {
            answer_holds,
            answer_gates,
            retry,
            fixes,
            cost_cap_usd,
        } = over;
        WatchModeTable {
            answer_holds,
            answer_gates,
            retry,
            fixes,
            cost_cap_usd,
            notify: None,
            old_keys: Vec::new(),
        }
    }
}

impl ModeOverride {
    /// Refuse a cap that isn't a positive number. The error names the key; the caller adds the
    /// table.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if let Some(cap) = self.cost_cap_usd {
            if !cap.is_finite() || cap <= 0.0 {
                return Err(format!(
                    "`cost_cap_usd` must be a number above 0, not {cap}"
                ));
            }
        }
        Ok(())
    }

    /// The limits these keys give laid over `off`: a policy's, or a new mode's.
    pub fn over_off(&self) -> Limits {
        Limits::off().with(self)
    }
}

/// The mode that allows nothing, and the one in force when no other is.
pub const OFF: &str = "off";
/// The built-in modes, with their values.
pub fn built_in(name: &str) -> Option<Limits> {
    match name {
        OFF => Some(Limits::off()),
        "day" => Some(Limits::day()),
        "night" => Some(Limits::night()),
        _ => None,
    }
}

/// The names of the built-in modes.
pub const BUILT_IN: [&str; 3] = [OFF, "day", "night"];

/// The modes of a machine: the built-ins, with the owner's tables of config.toml.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WatchModes {
    overrides: BTreeMap<String, ModeOverride>,
    /// The `notify` of each table that sets one.
    notify: BTreeMap<String, NotifyMode>,
    /// The old names of `fixes` the tables have, each with its table (#4629).
    old_names: Vec<String>,
}

impl WatchModes {
    /// The modes `tables` (`[queue.watch_modes]`) give, which were validated when the config was
    /// read.
    pub fn new(tables: BTreeMap<String, WatchModeTable>) -> Self {
        let mut overrides = BTreeMap::new();
        let mut notify = BTreeMap::new();
        let mut old_names = Vec::new();
        for (name, table) in tables {
            for key in &table.old_keys {
                old_names.push(format!("`[queue.watch_modes.{name}] {key}`"));
            }
            let (over, said) = table.split();
            if let Some(said) = said {
                notify.insert(name.clone(), said);
            }
            overrides.insert(name, over);
        }
        WatchModes {
            overrides,
            notify,
            old_names,
        }
    }

    /// The old names of `fixes` (#4629) the tables of config.toml use, each with its table:
    /// `` `[queue.watch_modes.night] fix_attempts` ``. They are read as `fixes`.
    pub fn old_names(&self) -> &[String] {
        &self.old_names
    }

    /// What a person is told of while the mode `name` is in force (#4473): its table's `notify`,
    /// else `unhandled`. `off` is never changed.
    pub fn notify(&self, name: &str) -> NotifyMode {
        if name == OFF {
            return NotifyMode::Unhandled;
        }
        self.notify.get(name).copied().unwrap_or_default()
    }

    /// The limits of the mode `name`: a built-in's own values, else `off`'s, with its table on
    /// top. `None` for a mode that doesn't exist. `off` is never changed.
    pub fn get(&self, name: &str) -> Option<Limits> {
        if name == OFF {
            return Some(Limits::off());
        }
        let over = self.overrides.get(name);
        match (built_in(name), over) {
            (Some(base), Some(over)) => Some(base.with(over)),
            (Some(base), None) => Some(base),
            (None, Some(over)) => Some(over.over_off()),
            (None, None) => None,
        }
    }

    /// The names of every mode: the built-ins first, then the owner's.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = BUILT_IN.iter().map(|n| n.to_string()).collect();
        for name in self.overrides.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }
}

/// Refuse a `[queue.watch_modes]` table that changes `off`, has a name that isn't a plain word, or
/// a key or gate kind that doesn't exist. Reads the raw TOML, so the error names the table and the
/// key or kind.
pub(crate) fn validate_watch_modes(raw: &toml::Value) -> Result<()> {
    let Some(modes) = raw.get("queue").and_then(|q| q.get("watch_modes")) else {
        return Ok(());
    };
    let Some(modes) = modes.as_table() else {
        return Err(ConductorError::Config(
            "`[queue.watch_modes]` must be a table of modes".to_string(),
        ));
    };
    for (name, value) in modes {
        let table = format!("[queue.watch_modes.{name}]");
        if name == OFF {
            return Err(ConductorError::Config(format!(
                "`{table}`: `off` can't be changed; it always allows nothing"
            )));
        }
        if !is_mode_name(name) {
            return Err(ConductorError::Config(format!(
                "`{table}`: a mode's name is letters, digits, `-` and `_`"
            )));
        }
        let mut value = value.clone();
        if let Some(keys) = value.as_table_mut() {
            read_old_fix_keys(keys, built_fixes(name).as_ref())
                .map_err(|e| ConductorError::Config(format!("`{table}`: {e}")))?;
        }
        let value = &value;
        if let Some(keys) = value.as_table() {
            if let Some(key) = keys.keys().find(|k| !MODE_KEYS.contains(&k.as_str())) {
                return Err(ConductorError::Config(format!(
                    "`{table}`: unknown key `{key}`; the keys are {}",
                    MODE_KEYS.join(", ")
                )));
            }
            if let Some(notify) = keys.get("notify") {
                let known = notify.as_str().and_then(NotifyMode::parse).is_some();
                if !known {
                    let names: Vec<&str> = NotifyMode::ALL.iter().map(|m| m.name()).collect();
                    return Err(ConductorError::Config(format!(
                        "`{table}` notify: unknown value {notify}; the values are {}",
                        names.join(", ")
                    )));
                }
                let mut rest = keys.clone();
                rest.remove("notify");
                parse_override(&toml::Value::Table(rest), &table)
                    .map_err(ConductorError::Config)?;
                continue;
            }
        }
        parse_override(value, &table).map_err(ConductorError::Config)?;
    }
    Ok(())
}

/// Read one table of keys (`table` names it in the error): an unknown key or gate kind is refused
/// with its name.
pub(crate) fn parse_override(
    value: &toml::Value,
    table: &str,
) -> std::result::Result<ModeOverride, String> {
    if let Some(keys) = value.as_table() {
        for key in keys.keys() {
            if !KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "`{table}`: unknown key `{key}`; the keys are {}",
                    KEYS.join(", ")
                ));
            }
        }
        if let Some(gates) = keys.get("answer_gates").and_then(toml::Value::as_array) {
            for gate in gates {
                let known = gate
                    .as_str()
                    .is_some_and(|g| GateKind::ALL.iter().any(|k| k.name() == g));
                if !known {
                    let names: Vec<&str> = GateKind::ALL.iter().map(|k| k.name()).collect();
                    return Err(format!(
                        "`{table}` answer_gates: unknown gate kind {gate}; the kinds are {}",
                        names.join(", ")
                    ));
                }
            }
        }
    }
    let over: ModeOverride = value
        .clone()
        .try_into()
        .map_err(|e| format!("`{table}`: {e}"))?;
    over.validate().map_err(|e| format!("`{table}`: {e}"))?;
    Ok(over)
}

/// The keys of a mode and of a policy.
pub const KEYS: [&str; 5] = [
    "answer_holds",
    "answer_gates",
    "retry",
    "fixes",
    "cost_cap_usd",
];

/// The keys of a machine's mode: those of a policy, and `notify` (#4473).
pub const MODE_KEYS: [&str; 6] = [
    "answer_holds",
    "answer_gates",
    "retry",
    "fixes",
    "cost_cap_usd",
    "notify",
];

/// The old names of `fixes` (#4629), which a table may still use: a number of attempts and a
/// number of hours.
pub const OLD_FIX_KEYS: [&str; 2] = ["fix_attempts", "fix_hours"];

/// Turn the old names of `fixes` in `table`, `fix_attempts` and `fix_hours`, into `fixes`: the
/// one place that reads them (#4629). A number the table leaves out takes its value from
/// `under`, the limits the table is laid over (none: 0), and a 0 in either is `"none"`, so the
/// limits are the ones the two numbers gave before. Returns the old names found. Refuses an old
/// name beside `fixes`, naming both, and a value that isn't a whole number of 0 or more. The
/// caller adds the table to the error.
pub(crate) fn read_old_fix_keys(
    table: &mut toml::Table,
    under: Option<&Fixes>,
) -> std::result::Result<Vec<&'static str>, String> {
    let found: Vec<&'static str> = OLD_FIX_KEYS
        .into_iter()
        .filter(|k| table.contains_key(*k))
        .collect();
    let Some(first) = found.first() else {
        return Ok(found);
    };
    if table.contains_key("fixes") {
        return Err(format!(
            "`{first}` and `fixes` are the same setting, under its old and its new name; keep \
             only `fixes`"
        ));
    }
    let number = |key: &str| -> std::result::Result<Option<u64>, String> {
        match table.get(key) {
            None => Ok(None),
            Some(toml::Value::Integer(n)) => u32::try_from(*n)
                .map(|n| Some(u64::from(n)))
                .map_err(|_| format!("`{key}` must be a whole number of 0 or more, not {n}")),
            Some(other) => Err(format!(
                "`{key}` must be a whole number of 0 or more, not {other}"
            )),
        }
    };
    let attempts = number("fix_attempts")?.unwrap_or(under.map_or(0, |f| u64::from(f.attempts)));
    let longest_secs = number("fix_hours")?
        .map(|hours| hours * 3600)
        .unwrap_or(under.map_or(0, |f| f.longest.as_secs()));
    for key in OLD_FIX_KEYS {
        table.remove(key);
    }
    let fixes = if attempts == 0 || longest_secs == 0 {
        toml::Value::String("none".to_string())
    } else {
        let mut parts = toml::Table::new();
        // `attempts` came from a u32, so it fits an i64.
        parts.insert(
            "attempts".to_string(),
            toml::Value::Integer(attempts as i64),
        );
        parts.insert(
            "longest".to_string(),
            toml::Value::String(duration_text(Duration::from_secs(longest_secs))),
        );
        toml::Value::Table(parts)
    };
    table.insert("fixes".to_string(), fixes);
    Ok(found)
}

/// `[queue.agent]` of a repo's pipeline.toml, with the old names of `fixes` read as `fixes`
/// over `off` (#4629).
pub(crate) fn deserialize_policy<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<ModeOverride>, D::Error> {
    let mut value = toml::Value::deserialize(d)?;
    if let Some(table) = value.as_table_mut() {
        read_old_fix_keys(table, None).map_err(serde::de::Error::custom)?;
    }
    value.try_into().map(Some).map_err(serde::de::Error::custom)
}

/// `[queue.watch_modes]` of config.toml, with the old names of `fixes` in each table read as
/// `fixes` over the mode's built-in values, or `off`'s for a new mode (#4629).
pub(crate) fn deserialize_watch_modes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<BTreeMap<String, WatchModeTable>, D::Error> {
    let raw = BTreeMap::<String, toml::Value>::deserialize(d)?;
    raw.into_iter()
        .map(|(name, mut value)| {
            let at = format!("`[queue.watch_modes.{name}]`");
            let old_keys = match value.as_table_mut() {
                Some(table) => read_old_fix_keys(table, built_fixes(&name).as_ref())
                    .map_err(|e| format!("{at}: {e}"))?,
                None => Vec::new(),
            };
            let mut table: WatchModeTable = value.try_into().map_err(|e| format!("{at}: {e}"))?;
            table.old_keys = old_keys;
            Ok((name, table))
        })
        .collect::<std::result::Result<_, String>>()
        .map_err(serde::de::Error::custom)
}

/// The `fixes` of the built-in mode `name`: what its table is laid over. None for a new mode.
fn built_fixes(name: &str) -> Option<Fixes> {
    built_in(name).and_then(|limits| limits.fixes)
}

/// The refusal of a `notify` in a repo's `[queue.agent]` (#4473).
pub const NOTIFY_IN_POLICY: &str = "`[queue.agent]`: `notify` is a key of the machine's \
     `[queue.watch_modes]` in config.toml, not of a repo's `[queue.agent]`";

/// Whether `name` can name a mode: letters, digits, `-` and `_`.
pub fn is_mode_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

// ---------------------------------------------------------------------------------------
// The current mode
// ---------------------------------------------------------------------------------------

/// The `_conductor_meta` key of the current mode.
const CURRENT_KEY: &str = "queue_watch_mode";

/// The current mode as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredMode {
    mode: String,
    /// RFC 3339; none while it lasts until it is changed.
    #[serde(default)]
    until: Option<String>,
    set_at: String,
}

/// The mode in force, with what it allows.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WatchModeStatus {
    /// Its name: `off` when none was set, or when the set one has ended.
    pub mode: String,
    /// When it ends and `off` is in force again (RFC 3339); none while it lasts until it is
    /// changed.
    pub until: Option<String>,
    /// What it lets an agent do, before a repo's `[queue.agent]` limits it.
    pub limits: Limits,
    /// What a person is told of while it is in force (#4473): `unhandled`, `all` or `none`.
    pub notify: NotifyMode,
}

impl WatchModeStatus {
    /// `off`, as when nothing was set.
    pub fn off() -> Self {
        WatchModeStatus {
            mode: OFF.to_string(),
            until: None,
            limits: Limits::off(),
            notify: NotifyMode::Unhandled,
        }
    }

    /// One line: "night until 2026-12-26 08:00 (holds; …)".
    pub fn line(&self) -> String {
        let until = match &self.until {
            Some(until) => match DateTime::parse_from_rfc3339(until) {
                Ok(at) => format!(
                    " until {}",
                    at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
                ),
                Err(_) => format!(" until {until}"),
            },
            None => String::new(),
        };
        format!(
            "{}{until} ({}; notify {})",
            self.mode,
            self.limits.summary(),
            self.notify
        )
    }
}

/// The mode in force at `now`: the stored one, or `off` when none is, when its time is up, or when
/// the config no longer has it.
pub fn current_mode(
    conn: &Connection,
    modes: &WatchModes,
    now: DateTime<Utc>,
) -> Result<WatchModeStatus> {
    let Some(stored) = read_stored(conn)? else {
        return Ok(WatchModeStatus::off());
    };
    if let Some(until) = &stored.until {
        match DateTime::parse_from_rfc3339(until) {
            Ok(until) if until.with_timezone(&Utc) <= now => return Ok(WatchModeStatus::off()),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    until,
                    "queue: the watch mode's end can't be read ({e}): off"
                );
                return Ok(WatchModeStatus::off());
            }
        }
    }
    let Some(limits) = modes.get(&stored.mode) else {
        tracing::warn!(
            mode = stored.mode,
            "queue: the watch mode set is no longer in config.toml: off"
        );
        return Ok(WatchModeStatus::off());
    };
    Ok(WatchModeStatus {
        notify: modes.notify(&stored.mode),
        mode: stored.mode,
        until: stored.until,
        limits,
    })
}

/// When the mode in force at `now` was set (RFC 3339), naming this time it is in force; `None`
/// for `off` (#4473).
pub(crate) fn current_set_at(
    conn: &Connection,
    status: &WatchModeStatus,
) -> Result<Option<String>> {
    if status.mode == OFF {
        return Ok(None);
    }
    Ok(read_stored(conn)?.map(|stored| stored.set_at))
}

fn read_stored(conn: &Connection) -> Result<Option<StoredMode>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": CURRENT_KEY },
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.and_then(|value| match serde_json::from_str(&value) {
        Ok(stored) => Some(stored),
        Err(e) => {
            tracing::warn!(
                value,
                "queue: the stored watch mode can't be read ({e}): off"
            );
            None
        }
    }))
}

/// Set the mode `name` at `now`, for `duration` when given, else until it is changed. `off`
/// clears it. Whether the caller may is the caller's to check first
/// ([`super::authorize::authorize_set_mode`]).
pub(crate) fn store_mode(
    conn: &Connection,
    modes: &WatchModes,
    name: &str,
    duration: Option<Duration>,
    now: DateTime<Utc>,
) -> Result<WatchModeStatus> {
    let name = name.trim();
    if modes.get(name).is_none() {
        return Err(ConductorError::InvalidInput(format!(
            "unknown watch mode `{name}`: the modes are {}",
            modes.names().join(", ")
        )));
    }
    if name == OFF {
        conn.execute(
            "DELETE FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": CURRENT_KEY },
        )?;
        return current_mode(conn, modes, now);
    }
    let until = duration
        .map(|d| {
            chrono::Duration::from_std(d)
                .ok()
                .and_then(|d| now.checked_add_signed(d))
                .ok_or_else(|| {
                    ConductorError::InvalidInput("the watch mode's `--for` is too long".into())
                })
        })
        .transpose()?;
    let stored = StoredMode {
        mode: name.to_string(),
        until: until.map(|u| u.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        set_at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    };
    let value = serde_json::to_string(&stored)
        .map_err(|e| ConductorError::InvalidInput(format!("the watch mode: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
        named_params! { ":key": CURRENT_KEY, ":value": value },
    )?;
    current_mode(conn, modes, now)
}

/// A `--for` duration: a whole number and `s`, `m`, `h` or `d` (`10h`, `90m`, `2d`).
pub fn parse_for(value: &str) -> Result<Duration> {
    let value = value.trim();
    let parsed = match value.strip_suffix('d') {
        Some(days) if !days.is_empty() && days.bytes().all(|b| b.is_ascii_digit()) => days
            .parse::<u64>()
            .ok()
            .and_then(|d| d.checked_mul(86_400))
            .map(Duration::from_secs),
        _ => crate::pipeline::queue_config::parse_duration(value),
    };
    match parsed {
        Some(d) if !d.is_zero() => Ok(d),
        _ => Err(ConductorError::InvalidInput(format!(
            "`{value}` is not a duration such as 10h, 90m or 2d"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::create_test_conn;

    fn kinds(names: &[GateKind]) -> BTreeSet<GateKind> {
        names.iter().copied().collect()
    }

    /// A file's `fixes` and `Fixes::new` refuse a part with one text, which `new` owns.
    #[test]
    fn a_files_fixes_refuses_a_part_with_the_text_of_new() {
        let table = |a: i64, l: &str| -> toml::Value {
            toml::from_str(&format!("attempts = {a}\nlongest = \"{l}\"")).unwrap()
        };
        assert_eq!(
            Fixes::from_value(&table(0, "1h")).unwrap_err(),
            Fixes::new(0, Duration::from_secs(3600)).unwrap_err()
        );
        assert_eq!(
            Fixes::from_value(&table(1, "0s")).unwrap_err(),
            Fixes::new(1, Duration::ZERO).unwrap_err()
        );
        assert!(Fixes::from_value(&table(-1, "1h"))
            .unwrap_err()
            .contains("not -1"));
    }

    fn fixes(attempts: u32, secs: u64) -> Fixes {
        Fixes::new(attempts, Duration::from_secs(secs)).unwrap()
    }

    /// `WatchModeTable` repeats the keys of `ModeOverride` (serde's `flatten` can't be used with
    /// `deny_unknown_fields`), so every key of `ModeOverride` must have the same schema,
    /// description included, in both (#4425).
    #[test]
    fn watch_mode_table_keeps_every_mode_override_key_as_it_is() {
        let table = schemars::schema_for!(WatchModeTable).to_value();
        let table = table["properties"].as_object().expect("table properties");
        let over = schemars::schema_for!(ModeOverride).to_value();
        let over = over["properties"].as_object().expect("override properties");
        assert!(!over.is_empty());
        for (key, schema) in over {
            assert_eq!(
                table.get(key),
                Some(schema),
                "`{key}` differs between ModeOverride and WatchModeTable"
            );
        }
        let extra: Vec<&String> = table.keys().filter(|k| !over.contains_key(*k)).collect();
        assert_eq!(extra, ["notify"], "WatchModeTable's own keys");
    }

    /// Every key of `ModeOverride` is in `KEYS`, and `with` applies each one.
    #[test]
    fn keys_cover_every_override_key_and_with_applies_each() {
        let all = ModeOverride {
            answer_holds: Some(true),
            answer_gates: Some(vec![GateKind::Plan]),
            retry: Some(true),
            fixes: Some(Some(fixes(3, 4 * 3600))),
            cost_cap_usd: Some(5.0),
        };
        let json = serde_json::to_value(&all).unwrap();
        let mut names: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        let mut keys = KEYS.to_vec();
        keys.sort_unstable();
        assert_eq!(names, keys);
        let applied = Limits::off().with(&all);
        assert!(applied.answer_holds && applied.retry);
        assert_eq!(applied.answer_gates, kinds(&[GateKind::Plan]));
        assert_eq!(applied.fixes, Some(fixes(3, 4 * 3600)));
        assert_eq!(applied.cost_cap_usd, Some(5.0));
    }

    #[test]
    fn the_built_in_modes_have_the_ticket_values() {
        let modes = WatchModes::default();
        let off = modes.get("off").unwrap();
        assert!(!off.answer_holds && !off.retry);
        assert!(off.answer_gates.is_empty());
        assert_eq!((off.fixes, off.cost_cap_usd), (None, None));

        let day = modes.get("day").unwrap();
        assert!(day.answer_holds && day.retry);
        assert!(day.answer_gates.is_empty());
        assert_eq!((day.fixes, day.cost_cap_usd), (None, Some(20.0)));

        let night = modes.get("night").unwrap();
        assert!(night.answer_holds && night.retry);
        assert_eq!(
            night.answer_gates,
            kinds(&[
                GateKind::Plan,
                GateKind::ReviewStop,
                GateKind::Pipeline,
                GateKind::RemovedTests
            ])
        );
        assert_eq!(
            (night.fixes, night.cost_cap_usd),
            (Some(fixes(1, 3600)), Some(20.0))
        );
        // What each allows, in words, is what it was with the two numbers.
        assert_eq!(off.summary(), "nothing");
        assert_eq!(day.summary(), "holds; retry; cap $20.00");
        assert_eq!(
            night.summary(),
            "holds; gates plan, review_stop, pipeline, removed_tests; retry; 1 fix of 1h; cap \
             $20.00"
        );
        assert_eq!(modes.get("weekend"), None);
        assert_eq!(modes.names(), vec!["off", "day", "night"]);
    }

    fn modes_of(text: &str) -> Result<WatchModes> {
        let raw: toml::Value = toml::from_str(text).unwrap();
        validate_watch_modes(&raw)?;
        let config: crate::config::Config = toml::from_str(text).unwrap();
        Ok(config.watch_modes())
    }

    #[test]
    fn a_changed_built_in_keeps_its_other_keys_and_a_new_mode_starts_from_off() {
        let modes = modes_of(
            "[queue.watch_modes.night]\nfix_attempts = 2\n\n\
             [queue.watch_modes.weekend]\nretry = true\n",
        )
        .unwrap();
        let night = modes.get("night").unwrap();
        assert_eq!(
            night,
            Limits {
                fixes: Some(fixes(2, 3600)),
                ..Limits::night()
            }
        );
        let weekend = modes.get("weekend").unwrap();
        assert_eq!(
            weekend,
            Limits {
                retry: true,
                ..Limits::off()
            }
        );
        assert_eq!(modes.names(), vec!["off", "day", "night", "weekend"]);
    }

    #[test]
    fn off_cant_be_changed() {
        let err = modes_of("[queue.watch_modes.off]\nretry = true\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[queue.watch_modes.off]"), "{err}");
        assert!(err.contains("can't be changed"), "{err}");
    }

    #[test]
    fn an_unknown_key_or_gate_kind_is_refused_with_its_name() {
        let err = modes_of("[queue.watch_modes.night]\nfix_attemps = 2\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("fix_attemps"), "{err}");
        assert!(err.contains("[queue.watch_modes.night]"), "{err}");
        let err = modes_of("[queue.watch_modes.weekend]\nanswer_gates = [\"plan\", \"merge\"]\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"merge\""), "{err}");
        assert!(err.contains("[queue.watch_modes.weekend]"), "{err}");
        let err = modes_of("[queue.watch_modes.weekend]\ncost_cap_usd = -1\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("cost_cap_usd"), "{err}");
    }

    /// Every key of `WatchModeTable` is in `MODE_KEYS`: `KEYS` and `notify` (#4473).
    #[test]
    fn mode_keys_cover_every_table_key() {
        let all = WatchModeTable {
            answer_holds: Some(true),
            answer_gates: Some(vec![GateKind::Plan]),
            retry: Some(true),
            fixes: Some(Some(fixes(3, 4 * 3600))),
            cost_cap_usd: Some(5.0),
            notify: Some(NotifyMode::All),
            old_keys: Vec::new(),
        };
        let json = serde_json::to_value(&all).unwrap();
        let mut names: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        let mut keys = MODE_KEYS.to_vec();
        keys.sort_unstable();
        assert_eq!(names, keys);
        let (over, notify) = all.split();
        assert_eq!(notify, Some(NotifyMode::All));
        assert_eq!(Limits::off().with(&over).fixes, Some(fixes(3, 4 * 3600)));
    }

    #[test]
    fn notify_takes_its_three_values_and_is_read_per_mode() {
        let modes = modes_of(
            "[queue.watch_modes.night]\nnotify = \"none\"\n\n\
             [queue.watch_modes.day]\nnotify = \"all\"\n\n\
             [queue.watch_modes.weekend]\nretry = true\nnotify = \"unhandled\"\n\n\
             [queue.watch_modes.evening]\nretry = true\n",
        )
        .unwrap();
        assert_eq!(modes.notify("night"), NotifyMode::None);
        assert_eq!(modes.notify("day"), NotifyMode::All);
        assert_eq!(modes.notify("weekend"), NotifyMode::Unhandled);
        assert_eq!(
            modes.notify("evening"),
            NotifyMode::Unhandled,
            "the default"
        );
        assert_eq!(modes.notify("off"), NotifyMode::Unhandled);
        // The other keys of a table with `notify` still apply.
        assert_eq!(modes.get("night").unwrap(), Limits::night());
        assert!(modes.get("weekend").unwrap().retry);
        // The built-ins tell of what is unhandled.
        let built_in = WatchModes::default();
        for name in BUILT_IN {
            assert_eq!(built_in.notify(name), NotifyMode::Unhandled, "{name}");
        }

        // The mode in force carries its own.
        let conn = create_test_conn();
        let now = Utc::now();
        let set = store_mode(&conn, &modes, "night", None, now).unwrap();
        assert_eq!(set.notify, NotifyMode::None);
        assert!(set.line().contains("notify none"), "{}", set.line());
        let set = store_mode(&conn, &modes, "day", None, now).unwrap();
        assert_eq!(set.notify, NotifyMode::All);
        assert_eq!(
            current_mode(&conn, &modes, now).unwrap().notify,
            NotifyMode::All
        );
        let json = serde_json::to_value(&set).unwrap();
        assert_eq!(json["notify"], "all");
    }

    #[test]
    fn an_unknown_notify_value_is_refused_with_its_name() {
        let err = modes_of("[queue.watch_modes.night]\nnotify = \"some\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[queue.watch_modes.night]"), "{err}");
        assert!(err.contains("notify"), "{err}");
        assert!(err.contains("\"some\""), "{err}");
        assert!(err.contains("unhandled, all, none"), "{err}");
        let err = modes_of("[queue.watch_modes.night]\nnotify = true\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("notify"), "{err}");
        // `off` can't be changed, `notify` included.
        let err = modes_of("[queue.watch_modes.off]\nnotify = \"all\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("can't be changed"), "{err}");
        // Another key of a table with `notify` is still checked.
        let err = modes_of("[queue.watch_modes.night]\nnotify = \"all\"\nretries = true\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("retries"), "{err}");
    }

    #[test]
    fn the_stricter_of_two_is_taken_key_by_key() {
        let mode = Limits::night();
        let policy = Limits {
            answer_holds: false,
            answer_gates: kinds(&[GateKind::Plan, GateKind::Pipeline]),
            retry: true,
            fixes: None,
            cost_cap_usd: Some(5.0),
        };
        let both = mode.stricter(&policy);
        assert!(!both.answer_holds, "false over true");
        assert!(both.retry);
        assert_eq!(
            both.answer_gates,
            kinds(&[GateKind::Plan, GateKind::Pipeline])
        );
        assert_eq!(both.fixes, None, "no fixes over one");
        assert_eq!(both.cost_cap_usd, Some(5.0));
        // A policy without a cap leaves the mode's.
        let no_cap = Limits {
            cost_cap_usd: None,
            ..policy
        };
        assert_eq!(mode.stricter(&no_cap).cost_cap_usd, Some(20.0));
        assert_eq!(
            Limits::off().stricter(&Limits::night()).cost_cap_usd,
            Some(20.0)
        );
    }

    #[test]
    fn the_default_mode_is_off_and_a_mode_for_a_time_ends_in_off() {
        let conn = create_test_conn();
        let modes = WatchModes::default();
        let now = Utc::now();
        assert_eq!(
            current_mode(&conn, &modes, now).unwrap(),
            WatchModeStatus::off()
        );

        let set = store_mode(&conn, &modes, "night", Some(Duration::from_secs(3600)), now).unwrap();
        assert_eq!(set.mode, "night");
        assert!(set.until.is_some());
        assert_eq!(set.limits, Limits::night());
        let later = now + chrono::Duration::minutes(59);
        assert_eq!(current_mode(&conn, &modes, later).unwrap().mode, "night");
        let after = now + chrono::Duration::minutes(61);
        assert_eq!(
            current_mode(&conn, &modes, after).unwrap(),
            WatchModeStatus::off()
        );

        let set = store_mode(&conn, &modes, "day", None, now).unwrap();
        assert_eq!((set.mode.as_str(), set.until), ("day", None));
        let years = now + chrono::Duration::days(800);
        assert_eq!(current_mode(&conn, &modes, years).unwrap().mode, "day");

        store_mode(&conn, &modes, "off", None, now).unwrap();
        assert_eq!(
            current_mode(&conn, &modes, now).unwrap(),
            WatchModeStatus::off()
        );
    }

    #[test]
    fn an_unknown_mode_is_refused_and_a_removed_one_reads_as_off() {
        let conn = create_test_conn();
        let err = store_mode(&conn, &WatchModes::default(), "weekend", None, Utc::now())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("weekend") && err.contains("off, day, night"),
            "{err}"
        );

        let mut tables = BTreeMap::new();
        tables.insert(
            "weekend".to_string(),
            ModeOverride {
                retry: Some(true),
                ..ModeOverride::default()
            }
            .into(),
        );
        let with_weekend = WatchModes::new(tables);
        store_mode(&conn, &with_weekend, "weekend", None, Utc::now()).unwrap();
        assert_eq!(
            current_mode(&conn, &with_weekend, Utc::now()).unwrap().mode,
            "weekend"
        );
        assert_eq!(
            current_mode(&conn, &WatchModes::default(), Utc::now()).unwrap(),
            WatchModeStatus::off()
        );
    }

    #[test]
    fn fixes_is_read_as_a_value_and_as_none_in_config_toml() {
        let modes = modes_of(
            "[queue.watch_modes.night]\nfixes = \"none\"\n\n\
             [queue.watch_modes.day]\nfixes = { attempts = 2, longest = \"30m\" }\n\n\
             [queue.watch_modes.weekend]\nretry = true\n\n\
             [queue.watch_modes.evening]\n\
             fixes = { attempts = 3, longest = \"90m\" }\n",
        )
        .unwrap();
        assert_eq!(
            modes.get("night").unwrap(),
            Limits {
                fixes: None,
                ..Limits::night()
            }
        );
        assert_eq!(
            modes.get("day").unwrap(),
            Limits {
                fixes: Some(fixes(2, 1800)),
                ..Limits::day()
            }
        );
        // Left out, it keeps the value it is laid over: `off`'s for a new mode.
        assert_eq!(modes.get("weekend").unwrap().fixes, None);
        assert_eq!(modes.get("evening").unwrap().fixes, Some(fixes(3, 5400)));
        assert!(modes.old_names().is_empty());
    }

    #[test]
    fn a_bad_fixes_is_refused_in_config_toml_naming_the_part() {
        for (value, named) in [
            ("{ attempts = 1 }", "`longest` is missing"),
            ("{ longest = \"1h\" }", "`attempts` is missing"),
            (
                "{ attempts = 0, longest = \"1h\" }",
                "`attempts` must be 1 or more",
            ),
            (
                "{ attempts = 1, longest = \"0m\" }",
                "`longest` must be a minute or more, not \"0m\"",
            ),
            (
                "{ attempts = 1, longest = \"30s\" }",
                "`longest` must be a minute or more",
            ),
            (
                "{ attempts = 1, longest = 1 }",
                "`longest` must be a duration",
            ),
            (
                "{ attempts = 1, longest = \"1 hour\" }",
                "`longest` must be a duration",
            ),
            (
                "{ attempts = \"1\", longest = \"1h\" }",
                "`attempts` must be a whole number",
            ),
            (
                "{ attempts = 1, longest = \"1h\", hours = 1 }",
                "unknown part `hours`",
            ),
            ("2", "`fixes` must be \"none\" or a table"),
            ("\"some\"", "`fixes` must be \"none\" or a table"),
        ] {
            let text = format!("[queue.watch_modes.weekend]\nfixes = {value}\n");
            let err = modes_of(&text).unwrap_err().to_string();
            assert!(err.contains(named), "{value}: {err}");
            assert!(
                err.contains("[queue.watch_modes.weekend]"),
                "{value}: {err}"
            );
            // The typed parse alone words it the same way.
            let err = toml::from_str::<crate::config::Config>(&text)
                .unwrap_err()
                .to_string();
            assert!(err.contains(named), "{value}: {err}");
        }
    }

    #[test]
    fn the_old_names_give_the_limits_they_gave_before_in_config_toml() {
        // Before #4629 a table's `fix_attempts` and `fix_hours` were laid over the mode's own
        // numbers one by one, and an agent could fix only when both were above 0.
        let modes = modes_of(
            "[queue.watch_modes.night]\nfix_attempts = 2\n\n\
             [queue.watch_modes.day]\nfix_hours = 3\n\n\
             [queue.watch_modes.weekend]\nfix_attempts = 2\nfix_hours = 3\n\n\
             [queue.watch_modes.evening]\nfix_attempts = 2\n\n\
             [queue.watch_modes.late]\nfix_attempts = 0\nfix_hours = 4\n",
        )
        .unwrap();
        // Only one over a built-in mode: the other is the mode's.
        assert_eq!(
            modes.get("night").unwrap(),
            Limits {
                fixes: Some(fixes(2, 3600)),
                ..Limits::night()
            }
        );
        assert_eq!(modes.get("day").unwrap(), Limits::day(), "0 attempts: none");
        // Both, and a new mode's, over `off`.
        assert_eq!(
            modes.get("weekend").unwrap().fixes,
            Some(fixes(2, 3 * 3600))
        );
        assert_eq!(modes.get("evening").unwrap().fixes, None, "0 hours: none");
        assert_eq!(modes.get("late").unwrap().fixes, None, "a 0: none");
        // Each is the same as its new form.
        let new = modes_of(
            "[queue.watch_modes.night]\nfixes = { attempts = 2, longest = \"1h\" }\n\n\
             [queue.watch_modes.day]\nfixes = \"none\"\n\n\
             [queue.watch_modes.weekend]\nfixes = { attempts = 2, longest = \"3h\" }\n\n\
             [queue.watch_modes.evening]\nfixes = \"none\"\n\n\
             [queue.watch_modes.late]\nfixes = \"none\"\n",
        )
        .unwrap();
        for name in modes.names() {
            assert_eq!(modes.get(&name), new.get(&name), "{name}");
        }
        // `queue watch-mode` names them.
        assert_eq!(
            modes.old_names(),
            [
                "`[queue.watch_modes.day] fix_hours`",
                "`[queue.watch_modes.evening] fix_attempts`",
                "`[queue.watch_modes.late] fix_attempts`",
                "`[queue.watch_modes.late] fix_hours`",
                "`[queue.watch_modes.night] fix_attempts`",
                "`[queue.watch_modes.weekend] fix_attempts`",
                "`[queue.watch_modes.weekend] fix_hours`",
            ]
        );
        // Written back, a table holds the new name.
        let config: crate::config::Config =
            toml::from_str("[queue.watch_modes.weekend]\nfix_attempts = 2\nfix_hours = 3\n")
                .unwrap();
        let text = toml::to_string(&config.queue.watch_modes["weekend"]).unwrap();
        assert!(text.contains("attempts = 2"), "{text}");
        assert!(text.contains("longest = \"3h\""), "{text}");
        assert!(!text.contains("fix_"), "{text}");
    }

    #[test]
    fn an_old_and_the_new_name_together_are_refused_in_config_toml() {
        for old in ["fix_attempts = 1", "fix_hours = 1"] {
            let text = format!("[queue.watch_modes.night]\n{old}\nfixes = \"none\"\n");
            let err = modes_of(&text).unwrap_err().to_string();
            let key = old.split(' ').next().unwrap();
            assert!(err.contains(&format!("`{key}`")), "{err}");
            assert!(err.contains("`fixes`"), "{err}");
            assert!(err.contains("keep only `fixes`"), "{err}");
            assert!(err.contains("[queue.watch_modes.night]"), "{err}");
            let err = toml::from_str::<crate::config::Config>(&text)
                .unwrap_err()
                .to_string();
            assert!(err.contains("keep only `fixes`"), "{err}");
        }
        let err = modes_of("[queue.watch_modes.night]\nfix_hours = \"1h\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("`fix_hours` must be a whole number"), "{err}");
    }

    #[test]
    fn the_stricter_of_two_fixes_is_none_if_either_has_none_else_the_lower_of_each_part() {
        let with = |fixes: Option<Fixes>| Limits {
            fixes,
            ..Limits::night()
        };
        let stricter = |a: Option<Fixes>, b: Option<Fixes>| with(a).stricter(&with(b)).fixes;
        let short_many = Some(fixes(3, 1800));
        let long_few = Some(fixes(1, 2 * 3600));
        assert_eq!(stricter(None, None), None);
        assert_eq!(stricter(None, long_few), None);
        assert_eq!(stricter(short_many, None), None);
        // Each part on its own: the fewer attempts of one, the shorter mark of the other.
        assert_eq!(stricter(short_many, long_few), Some(fixes(1, 1800)));
        assert_eq!(stricter(long_few, short_many), Some(fixes(1, 1800)));
        assert_eq!(stricter(long_few, long_few), long_few);
    }

    #[test]
    fn limits_as_json_has_fixes_as_null_or_both_parts() {
        let with = Limits {
            answer_gates: kinds(&[GateKind::Plan]),
            fixes: Some(fixes(1, 3600)),
            ..Limits::day()
        };
        assert_eq!(
            serde_json::to_string(&with).unwrap(),
            "{\"answer_holds\":true,\"answer_gates\":[\"plan\"],\"retry\":true,\
             \"fixes\":{\"attempts\":1,\"longest\":\"1h\"},\"cost_cap_usd\":20.0}"
        );
        assert_eq!(
            serde_json::to_string(&Limits::day()).unwrap(),
            "{\"answer_holds\":true,\"answer_gates\":[],\"retry\":true,\"fixes\":null,\
             \"cost_cap_usd\":20.0}"
        );
        // `longest` is written in its largest whole unit.
        for (secs, text) in [(5400, "90m"), (7200, "2h"), (90, "90s")] {
            let json = serde_json::to_value(fixes(2, secs)).unwrap();
            assert_eq!(json, serde_json::json!({ "attempts": 2, "longest": text }));
        }
    }

    #[test]
    fn for_takes_hours_minutes_and_days() {
        assert_eq!(parse_for("10h").unwrap(), Duration::from_secs(36_000));
        assert_eq!(parse_for("90m").unwrap(), Duration::from_secs(5_400));
        assert_eq!(parse_for("2d").unwrap(), Duration::from_secs(172_800));
        for bad in ["", "0h", "10", "ten hours", "1.5h"] {
            assert!(parse_for(bad).is_err(), "{bad:?}");
        }
    }
}
