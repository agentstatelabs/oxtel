//! The remote configuration document: the settings a server may change,
//! and the settings in force, written the same way.

use std::fmt::Write as _;

use oxtel_sdk::trace::Sampler;
use yaml_rust2::{Yaml, YamlLoader};

/// The settings a server may change, from a remote configuration
/// document, or the settings in force, as [`Agent::effective`] reports
/// them.
///
/// The document is YAML, or JSON, which YAML reads too:
///
/// ```yaml
/// sampler: parentbased_traceidratio   # an OTEL_TRACES_SAMPLER value
/// sampler_arg: 0.25                   # its OTEL_TRACES_SAMPLER_ARG
/// traces_filter: info,my_app=debug    # RUST_LOG-style directives
/// logs_filter: warn
/// signals: { traces: true, metrics: true, logs: false }
/// ```
///
/// A document is a full desired state: a setting it leaves out (`None`
/// here) goes back to what the program started with, and an empty
/// document undoes every remote change. Endpoints, headers and
/// credentials aren't settings a server can change.
///
/// [`Agent::effective`]: crate::Agent::effective
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct RemoteConfig {
    /// The sampler, from `sampler` and `sampler_arg`.
    pub sampler: Option<Sampler>,
    /// Which spans to record, from `traces_filter`: directives like
    /// `info,my_app=debug`. The document only carries them; the program
    /// parses them when it applies the configuration.
    pub traces_filter: Option<String>,
    /// Which events to export as log records, from `logs_filter`.
    pub logs_filter: Option<String>,
    /// Whether traces are recorded, from `signals.traces`.
    pub traces: Option<bool>,
    /// Whether metrics are exported, from `signals.metrics`.
    pub metrics: Option<bool>,
    /// Whether log records are exported, from `signals.logs`.
    pub logs: Option<bool>,
}

/// The keys a document may have.
const KEYS: &[&str] = &[
    "sampler",
    "sampler_arg",
    "traces_filter",
    "logs_filter",
    "signals",
];
const SIGNALS: &[&str] = &["traces", "metrics", "logs"];

impl RemoteConfig {
    /// Read a document, all or nothing: an unknown key or a bad value is
    /// an error naming it, and nothing is taken from the document.
    ///
    /// ```
    /// use oxtel_opamp::RemoteConfig;
    /// use oxtel_sdk::trace::Sampler;
    ///
    /// let config = RemoteConfig::parse("sampler: traceidratio\nsampler_arg: 0.1").unwrap();
    /// assert_eq!(config.sampler, Some(Sampler::TraceIdRatio(0.1)));
    /// assert_eq!(config.logs_filter, None);
    ///
    /// assert!(RemoteConfig::parse("endpoint: http://elsewhere").is_err());
    /// assert_eq!(RemoteConfig::parse("").unwrap(), RemoteConfig::default());
    /// ```
    pub fn parse(document: &str) -> Result<RemoteConfig, String> {
        let docs = YamlLoader::load_from_str(document)
            .map_err(|e| format!("the document isn't valid YAML: {e}"))?;
        let root = match docs.as_slice() {
            [] | [Yaml::Null] => return Ok(RemoteConfig::default()),
            [root] => root,
            _ => return Err("there's more than one YAML document".into()),
        };
        let Yaml::Hash(map) = root else {
            return Err("the document isn't a mapping of settings".into());
        };
        let mut config = RemoteConfig::default();
        let mut sampler = None;
        let mut sampler_arg = None;
        for (key, value) in map {
            let Some(key) = key.as_str() else {
                return Err(format!("a key isn't text: {}", show(key)));
            };
            if value.is_null() {
                // `key: ~` is the same as leaving the key out.
                if !KEYS.contains(&key) {
                    return Err(unknown(key, KEYS));
                }
                continue;
            }
            match key {
                "sampler" => sampler = Some(text(key, value)?),
                "sampler_arg" => sampler_arg = Some(ratio(value)?),
                "traces_filter" => config.traces_filter = Some(filter(key, value)?),
                "logs_filter" => config.logs_filter = Some(filter(key, value)?),
                "signals" => {
                    let Yaml::Hash(signals) = value else {
                        return Err(format!(
                            "`signals` must be a mapping of signals to true or false, not {}",
                            show(value)
                        ));
                    };
                    for (signal, on) in signals {
                        let name = signal.as_str().unwrap_or_default();
                        let slot = match name {
                            "traces" => &mut config.traces,
                            "metrics" => &mut config.metrics,
                            "logs" => &mut config.logs,
                            _ => {
                                return Err(unknown(&format!("signals.{}", show(signal)), SIGNALS));
                            }
                        };
                        match on {
                            Yaml::Boolean(on) => *slot = Some(*on),
                            Yaml::Null => {}
                            other => {
                                return Err(format!(
                                    "`signals.{name}` must be true or false, not {}",
                                    show(other)
                                ));
                            }
                        }
                    }
                }
                _ => return Err(unknown(key, KEYS)),
            }
        }
        config.sampler = match (sampler, sampler_arg) {
            (None, None) => None,
            (None, Some(_)) => return Err("`sampler_arg` needs a `sampler`".into()),
            (Some(name), arg) => Some(sampler_from(name, arg)?),
        };
        Ok(config)
    }

    /// The document for these settings, in the form [`parse`](Self::parse)
    /// reads. Settings that are `None` are left out.
    pub fn to_yaml(&self) -> String {
        let mut out = String::new();
        if let Some(sampler) = &self.sampler {
            match sampler_name(sampler) {
                Some((name, arg)) => {
                    let _ = writeln!(out, "sampler: {name}");
                    if let Some(arg) = arg {
                        let _ = writeln!(out, "sampler_arg: {arg:?}");
                    }
                }
                None => {
                    let _ = writeln!(
                        out,
                        "# sampler: the program's own, which no OTEL_TRACES_SAMPLER value names"
                    );
                }
            }
        }
        for (key, filter) in [
            ("traces_filter", &self.traces_filter),
            ("logs_filter", &self.logs_filter),
        ] {
            if let Some(filter) = filter {
                let _ = writeln!(out, "{key}: {}", quoted(filter));
            }
        }
        let signals = [
            ("traces", self.traces),
            ("metrics", self.metrics),
            ("logs", self.logs),
        ];
        if signals.iter().any(|(_, on)| on.is_some()) {
            out.push_str("signals:\n");
            for (name, on) in signals {
                if let Some(on) = on {
                    let _ = writeln!(out, "  {name}: {on}");
                }
            }
        }
        out
    }
}

/// The `OTEL_TRACES_SAMPLER` name of `sampler`, and its argument, if it
/// has one: `None` for the samplers no name describes, such as a
/// parent-based sampler inside another.
pub fn sampler_name(sampler: &Sampler) -> Option<(&'static str, Option<f64>)> {
    Some(match sampler {
        Sampler::AlwaysOn => ("always_on", None),
        Sampler::AlwaysOff => ("always_off", None),
        Sampler::TraceIdRatio(ratio) => ("traceidratio", Some(*ratio)),
        Sampler::ParentBased(root) => match root.as_ref() {
            Sampler::AlwaysOn => ("parentbased_always_on", None),
            Sampler::AlwaysOff => ("parentbased_always_off", None),
            Sampler::TraceIdRatio(ratio) => ("parentbased_traceidratio", Some(*ratio)),
            Sampler::ParentBased(_) => return None,
        },
    })
}

fn sampler_from(name: &str, arg: Option<f64>) -> Result<Sampler, String> {
    let takes_ratio = matches!(name, "traceidratio" | "parentbased_traceidratio");
    if arg.is_some() && !takes_ratio {
        return Err(format!("the sampler `{name}` takes no `sampler_arg`"));
    }
    let arg = arg.map(|a| a.to_string());
    Sampler::from_name(name, arg.as_deref()).ok_or_else(|| {
        format!(
            "`sampler` must be an OTEL_TRACES_SAMPLER value: always_on, always_off, \
             traceidratio, parentbased_always_on, parentbased_always_off or \
             parentbased_traceidratio, not `{name}`"
        )
    })
}

fn text<'a>(key: &str, value: &'a Yaml) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("`{key}` must be text, not {}", show(value)))
}

fn filter(key: &str, value: &Yaml) -> Result<String, String> {
    let filter = text(key, value)?.trim();
    if filter.is_empty() {
        return Err(format!(
            "`{key}` is empty; leave it out for the program's own, or say `off`"
        ));
    }
    Ok(filter.to_string())
}

fn ratio(value: &Yaml) -> Result<f64, String> {
    let ratio = match value {
        Yaml::Real(r) => r.parse::<f64>().ok(),
        Yaml::Integer(i) => Some(*i as f64),
        Yaml::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    ratio.filter(|r| (0.0..=1.0).contains(r)).ok_or_else(|| {
        format!(
            "`sampler_arg` must be a number from 0 to 1, not {}",
            show(value)
        )
    })
}

fn unknown(key: &str, known: &[&str]) -> String {
    format!(
        "there's no setting `{key}`; a server can set only {}",
        known
            .iter()
            .map(|k| format!("`{k}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// A YAML value as an error message shows it.
fn show(value: &Yaml) -> String {
    match value {
        Yaml::Real(r) => r.clone(),
        Yaml::Integer(i) => i.to_string(),
        Yaml::String(s) => format!("{s:?}"),
        Yaml::Boolean(b) => b.to_string(),
        Yaml::Array(_) => "a list".into(),
        Yaml::Hash(_) => "a mapping".into(),
        Yaml::Alias(_) => "an alias".into(),
        Yaml::Null => "nothing".into(),
        Yaml::BadValue => "a bad value".into(),
    }
}

/// `s` as a double-quoted YAML string, with everything but printable
/// ASCII escaped, so no reader takes any of it for a line break.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ' '..='~' => out.push(c),
            c if (c as u32) <= 0xffff => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                let _ = write!(out, "\\U{:08x}", c as u32);
            }
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_whole_document() {
        let config = RemoteConfig::parse(
            "sampler: parentbased_traceidratio\n\
             sampler_arg: 0.25\n\
             traces_filter: info,my_app=debug\n\
             logs_filter: warn\n\
             signals: { traces: true, metrics: true, logs: false }\n",
        )
        .unwrap();
        assert_eq!(
            config,
            RemoteConfig {
                sampler: Some(Sampler::ParentBased(Box::new(Sampler::TraceIdRatio(0.25)))),
                traces_filter: Some("info,my_app=debug".into()),
                logs_filter: Some("warn".into()),
                traces: Some(true),
                metrics: Some(true),
                logs: Some(false),
            }
        );
    }

    #[test]
    fn reads_json_too() {
        let config =
            RemoteConfig::parse(r#"{"sampler": "always_off", "signals": {"logs": false}}"#)
                .unwrap();
        assert_eq!(config.sampler, Some(Sampler::AlwaysOff));
        assert_eq!(config.logs, Some(false));
        assert_eq!(config.traces, None);
    }

    #[test]
    fn nothing_means_every_setting_goes_back() {
        for empty in ["", "  \n", "~", "# just a comment\n", "sampler: ~"] {
            assert_eq!(
                RemoteConfig::parse(empty).unwrap(),
                RemoteConfig::default(),
                "{empty:?}"
            );
        }
    }

    #[test]
    fn anything_unexpected_fails_the_whole_document() {
        for (document, reason) in [
            ("endpoint: http://elsewhere", "no setting `endpoint`"),
            ("sampler: zipkin", "`sampler` must be"),
            ("sampler: traceidratio\nsampler_arg: 2", "from 0 to 1"),
            ("sampler: traceidratio\nsampler_arg: lots", "from 0 to 1"),
            (
                "sampler: always_on\nsampler_arg: 0.5",
                "takes no `sampler_arg`",
            ),
            ("sampler_arg: 0.5", "needs a `sampler`"),
            ("traces_filter: 3", "must be text"),
            ("logs_filter: ''", "is empty"),
            ("signals: true", "must be a mapping"),
            ("signals: {profiles: true}", "signals.\"profiles\""),
            ("signals: {logs: maybe}", "must be true or false"),
            ("- sampler", "isn't a mapping"),
            ("sampler: [", "isn't valid YAML"),
            ("a: 1\n---\nb: 2", "more than one"),
        ] {
            let error = RemoteConfig::parse(document).unwrap_err();
            assert!(error.contains(reason), "{document:?}: {error}");
        }
    }

    #[test]
    fn the_document_it_writes_reads_back_the_same() {
        let config = RemoteConfig {
            sampler: Some(Sampler::ParentBased(Box::new(Sampler::TraceIdRatio(0.1)))),
            traces_filter: Some("info,\"odd\"=debug,\u{2028}\t\u{1f600}".into()),
            logs_filter: Some("off".into()),
            traces: Some(true),
            metrics: Some(false),
            logs: Some(true),
        };
        assert_eq!(RemoteConfig::parse(&config.to_yaml()).unwrap(), config);
        assert_eq!(RemoteConfig::default().to_yaml(), "");
    }

    #[test]
    fn every_named_sampler_has_its_name() {
        for name in [
            "always_on",
            "always_off",
            "traceidratio",
            "parentbased_always_on",
            "parentbased_always_off",
            "parentbased_traceidratio",
        ] {
            let sampler = Sampler::from_name(name, Some("0.5")).unwrap();
            assert_eq!(sampler_name(&sampler).unwrap().0, name);
        }
        let nested =
            Sampler::ParentBased(Box::new(Sampler::ParentBased(Box::new(Sampler::AlwaysOn))));
        assert_eq!(sampler_name(&nested), None);
        let config = RemoteConfig {
            sampler: Some(nested),
            ..RemoteConfig::default()
        };
        assert!(config.to_yaml().starts_with("# sampler:"));
    }
}
