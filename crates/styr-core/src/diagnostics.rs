//! Reading the phone app's crash, hang and memory reports (iOS MetricKit JSON),
//! for styrd's log and `styr diagnostics`.

use serde_json::Value;

/// One line per finding in a report: "crash: EXC_BAD_ACCESS (SIGSEGV) …".
pub fn summary(report: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let meta_line = |kind: &str, d: &Value| {
        let m = &d["diagnosticMetaData"];
        let mut parts: Vec<String> = Vec::new();
        for key in [
            "exceptionType",
            "exceptionCode",
            "signal",
            "terminationReason",
            "hangDuration",
            "virtualMemoryRegionInfo",
        ] {
            if let Some(v) = m.get(key).filter(|v| !v.is_null()) {
                let v = v
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string());
                parts.push(format!("{key} {v}"));
            }
        }
        if let Some(v) = m["appVersion"].as_str() {
            parts.push(format!("version {v}"));
        }
        format!("{kind}: {}", parts.join(", "))
    };
    for (key, kind) in [
        ("crashDiagnostics", "crash"),
        ("hangDiagnostics", "hang"),
        ("cpuExceptionDiagnostics", "cpu"),
        ("diskWriteExceptionDiagnostics", "disk writes"),
        ("appLaunchDiagnostics", "slow launch"),
    ] {
        for d in report[key].as_array().into_iter().flatten() {
            out.push(meta_line(kind, d));
        }
    }
    let exits = &report["applicationExitMetrics"]["foregroundExitData"];
    for (key, what) in [
        (
            "cumulativeMemoryResourceLimitExitCount",
            "closed for using too much memory",
        ),
        ("cumulativeAppWatchdogExitCount", "closed for hanging"),
        (
            "cumulativeBadAccessExitCount",
            "crashed (bad memory access)",
        ),
        ("cumulativeAbnormalExitCount", "crashed"),
        (
            "cumulativeIllegalInstructionExitCount",
            "crashed (illegal instruction)",
        ),
    ] {
        if let Some(n) = exits[key].as_u64().filter(|n| *n > 0) {
            out.push(format!("{what}: {n}× in the foreground"));
        }
    }
    if out.is_empty() {
        out.push("nothing notable".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_crash_report_reads_in_one_line() {
        let r = json!({"crashDiagnostics": [{"diagnosticMetaData": {
            "exceptionType": 1, "signal": 11, "appVersion": "1.0", "terminationReason": null}}]});
        assert_eq!(
            summary(&r),
            ["crash: exceptionType 1, signal 11, version 1.0"]
        );
        let m = json!({"applicationExitMetrics": {"foregroundExitData": {
            "cumulativeMemoryResourceLimitExitCount": 2, "cumulativeAbnormalExitCount": 0}}});
        assert_eq!(
            summary(&m),
            ["closed for using too much memory: 2× in the foreground"]
        );
    }
}
