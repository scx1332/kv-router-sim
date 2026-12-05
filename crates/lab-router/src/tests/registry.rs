//! `descriptors()` / `build_router()` and the params contract.

use super::*;

#[test]
fn descriptors_cover_every_kind_once() {
    let kinds: Vec<String> = crate::descriptors().into_iter().map(|d| d.kind).collect();
    assert_eq!(kinds, ALL_KINDS);
}

#[test]
fn descriptor_params_are_consistent() {
    for d in crate::descriptors() {
        assert!(!d.title.is_empty() && !d.description.is_empty(), "{}", d.kind);
        let mut names: Vec<&str> = d.params.iter().map(|p| p.name.as_str()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), d.params.len(), "{}: duplicate parameter names", d.kind);
        for p in &d.params {
            assert!(p.min <= p.default && p.default <= p.max, "{} {}: default out of range", d.kind, p.name);
            assert!(p.step > 0.0 && p.step <= p.max - p.min, "{} {}: bad step", d.kind, p.name);
            assert!(p.description.len() > 20, "{} {}: describe it", d.kind, p.name);
        }
        // A fresh router reports exactly these knobs, at their defaults.
        let r = build(&d.kind, 0);
        assert_eq!(r.kind(), d.kind);
        let params = r.params();
        let keys: Vec<&String> = params.keys().collect();
        let mut want: Vec<&String> = d.params.iter().map(|p| &p.name).collect();
        want.sort();
        assert_eq!(keys, want, "{}", d.kind);
        for p in &d.params {
            assert_eq!(params[&p.name], p.default, "{} {}", d.kind, p.name);
        }
    }
}

#[test]
fn set_param_enforces_ranges_and_names() {
    for d in crate::descriptors() {
        let mut r = build(&d.kind, 0);
        for p in &d.params {
            for ok in [p.min, p.max, p.default] {
                r.set_param(&p.name, ok).unwrap_or_else(|e| panic!("{} {} = {ok}: {e}", d.kind, p.name));
                assert_eq!(r.params()[&p.name], ok);
            }
            for bad in [p.min - p.step, p.max + p.step, f64::NAN, f64::INFINITY] {
                assert!(r.set_param(&p.name, bad).is_err(), "{} {} = {bad} accepted", d.kind, p.name);
            }
            if p.min == 0.0 && p.max == 1.0 && p.step == 1.0 {
                assert!(r.set_param(&p.name, 0.5).is_err(), "{} {}: switch took 0.5", d.kind, p.name);
            }
            r.set_param(&p.name, p.default).unwrap();
        }
        let err = r.set_param("no_such_knob", 1.0).unwrap_err();
        assert!(err.contains("no_such_knob"), "{err}");
    }
}

#[test]
fn kv_uses_dynamos_names_and_defaults() {
    let d = crate::descriptors().into_iter().find(|d| d.kind == "kv").unwrap();
    let get = |n: &str| d.params.iter().find(|p| p.name == n).unwrap_or_else(|| panic!("{n}")).default;
    assert_eq!(get("overlap_score_credit"), 1.0);
    assert_eq!(get("prefill_load_scale"), 1.0);
    assert_eq!(get("decode_active_request_weight"), 0.0);
    assert_eq!(get("router_temperature"), 0.0);
    assert_eq!(get("use_kv_events"), 1.0);
    assert_eq!(get("ttl_secs"), 120.0);
    assert_eq!(get("conditional_disagg"), 0.0);
    // kv-plus = kv's knobs + its own.
    let plus = crate::descriptors().into_iter().find(|d| d.kind == "kv-plus").unwrap();
    assert_eq!(plus.params[..d.params.len()], d.params[..]);
}

#[test]
fn build_router_applies_config_and_reports_errors() {
    let r = build_with("kv", 3, &[("overlap_score_credit", 0.5), ("use_kv_events", 0.0)]);
    assert_eq!(r.params()["overlap_score_credit"], 0.5);
    assert_eq!(r.params()["use_kv_events"], 0.0);

    let cfg = |kind: &str, params: &[(&str, f64)]| RouterConfig {
        kind: kind.into(),
        seed: 0,
        params: params.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
    };
    let err = crate::build_router(&cfg("kv-smart", &[])).err().unwrap();
    assert!(err.contains("unknown router kind `kv-smart`") && err.contains("round-robin"), "{err}");
    let err = crate::build_router(&cfg("kv", &[("overlap_weight", 1.0)])).err().unwrap();
    assert!(err.contains("overlap_weight") && err.contains("overlap_score_credit"), "{err}");
    let err = crate::build_router(&cfg("kv", &[("router_temperature", -1.0)])).err().unwrap();
    assert!(err.contains("out of range"), "{err}");
    let err = crate::build_router(&cfg("template", &[("x", 1.0)])).err().unwrap();
    assert!(err.contains("unknown parameter `x`"), "{err}");
    let err = crate::build_router(&cfg("round-robin", &[("session_ttl_secs", 5.0)])).err().unwrap();
    assert!(err.contains("unknown parameter"), "{err}");
}
