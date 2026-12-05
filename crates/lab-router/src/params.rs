//! Tunable knobs ("params") shared by every policy.
//!
//! A policy keeps its knobs in a plain struct with typed fields (fast to read
//! on the hot path) and implements [`Knobs`] to describe them. This module
//! then provides, once for everyone: range checking, loading from
//! `RouterConfig::params`, and the `params()` map the dashboard displays.
//! The `ParamSpec`s double as the descriptor the dashboard renders controls
//! from, so the ranges shown there are exactly the ranges enforced here.

use lab_types::ParamSpec;
use std::collections::BTreeMap;

/// Shorthand constructor for a [`ParamSpec`].
pub fn spec(name: &str, description: &str, default: f64, min: f64, max: f64, step: f64) -> ParamSpec {
    ParamSpec { name: name.to_string(), description: description.to_string(), default, min, max, step }
}

/// A 0/1 switch, displayed as a toggle.
pub fn toggle(name: &str, description: &str, default_on: bool) -> ParamSpec {
    spec(name, description, if default_on { 1.0 } else { 0.0 }, 0.0, 1.0, 1.0)
}

/// Implemented by each policy's knob struct.
pub trait Knobs {
    /// Every knob, in display order.
    fn specs(&self) -> Vec<ParamSpec>;
    /// Current value of a knob (`None` for unknown names).
    fn get(&self, name: &str) -> Option<f64>;
    /// Store a value that [`validate`] already accepted. Returns `false` for
    /// unknown names.
    fn store(&mut self, name: &str, value: f64) -> bool;
}

/// A 0/1 toggle (see [`toggle`]) only accepts 0 or 1: `use_kv_events = 0.5`
/// would mean nothing.
fn is_toggle(spec: &ParamSpec) -> bool {
    spec.min == 0.0 && spec.max == 1.0 && spec.step == 1.0
}

/// Check `value` against the spec named `name`.
pub fn validate(specs: &[ParamSpec], name: &str, value: f64) -> Result<(), String> {
    let Some(spec) = specs.iter().find(|s| s.name == name) else {
        let known: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        return Err(if known.is_empty() {
            format!("unknown parameter `{name}` (this router has no parameters)")
        } else {
            format!("unknown parameter `{name}` (known: {})", known.join(", "))
        });
    };
    if !value.is_finite() {
        return Err(format!("parameter `{name}` must be a finite number, got {value}"));
    }
    if value < spec.min || value > spec.max {
        return Err(format!("parameter `{name}` = {value} is out of range [{}, {}]", spec.min, spec.max));
    }
    if is_toggle(spec) && value != 0.0 && value != 1.0 {
        return Err(format!("parameter `{name}` is a switch: use 0 or 1, got {value}"));
    }
    Ok(())
}

/// Validate, then store.
pub fn set_checked<K: Knobs>(knobs: &mut K, name: &str, value: f64) -> Result<(), String> {
    validate(&knobs.specs(), name, value)?;
    if knobs.store(name, value) {
        Ok(())
    } else {
        // Only reachable if `specs()` and `store()` disagree -- a bug in the
        // policy, reported instead of panicking.
        Err(format!("parameter `{name}` is described but not settable (router bug)"))
    }
}

/// All current values, keyed by name.
pub fn to_map<K: Knobs>(knobs: &K) -> BTreeMap<String, f64> {
    knobs.specs().into_iter().filter_map(|s| knobs.get(&s.name).map(|v| (s.name, v))).collect()
}

/// Apply `RouterConfig::params` on top of the defaults. Unknown names and
/// out-of-range values are errors (a typo in a scenario should not silently
/// run with the default).
pub fn apply_config<K: Knobs>(knobs: &mut K, params: &BTreeMap<String, f64>) -> Result<(), String> {
    for (name, &value) in params {
        set_checked(knobs, name, value)?;
    }
    Ok(())
}

/// Read a 0/1 toggle as a bool.
pub fn on(value: f64) -> bool {
    value >= 0.5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Demo {
        a: f64,
        flag: f64,
    }

    impl Knobs for Demo {
        fn specs(&self) -> Vec<ParamSpec> {
            vec![spec("a", "a real knob", 1.0, 0.0, 2.0, 0.1), toggle("flag", "a switch", false)]
        }
        fn get(&self, name: &str) -> Option<f64> {
            match name {
                "a" => Some(self.a),
                "flag" => Some(self.flag),
                _ => None,
            }
        }
        fn store(&mut self, name: &str, value: f64) -> bool {
            match name {
                "a" => self.a = value,
                "flag" => self.flag = value,
                _ => return false,
            }
            true
        }
    }

    #[test]
    fn range_and_integrality_are_enforced() {
        let mut d = Demo::default();
        assert!(set_checked(&mut d, "a", 1.5).is_ok());
        assert!(set_checked(&mut d, "a", 2.5).is_err());
        assert!(set_checked(&mut d, "a", f64::NAN).is_err());
        assert!(set_checked(&mut d, "flag", 0.5).is_err());
        assert!(set_checked(&mut d, "flag", 1.0).is_ok());
        let err = set_checked(&mut d, "nope", 1.0).unwrap_err();
        assert!(err.contains("known: a, flag"), "{err}");
        assert_eq!(to_map(&d).len(), 2);
    }
}
