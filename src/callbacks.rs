//! The main functionality: callbacks for rustc plugin systems.
//! Inspired by <https://github.com/facebookexperimental/MIRAI/blob/9cf3067309d591894e2d0cd9b1ee6e18d0fdd26c/checker/src/callbacks.rs>
extern crate rustc_driver;
extern crate rustc_hir;

use std::sync::atomic::AtomicBool;

use crate::analysis::pointsto::AliasAnalysis;
use crate::detector::memory::{InvalidFreeDetector, UseAfterFreeDetector};
use crate::options::{CrateNameList, DetectorKind, Options};
use log::{debug, warn};
use rustc_driver::Compilation;
use rustc_hir::def_id::LOCAL_CRATE;
use rustc_interface::interface;
use rustc_middle::mono::MonoItem;
use rustc_middle::ty::{Instance, TyCtxt, TypingEnv};

use crate::analysis::callgraph::CallGraph;

use crate::detector::atomic::AtomicityViolationDetector;
use crate::detector::lock::DeadlockDetector;
use crate::detector::panic::PanicDetector;
use crate::detector::report::Report;
use crate::options::OutputFormat;

pub struct LockBudCallbacks<'a> {
    options: Options,
    file_name: String,
    test_run: bool,
    /// Set when this compilation produced at least one bug report. Shared
    /// with the driver entry point so it can turn detections into a
    /// non-zero exit code (`--exit-code-on-bug`).
    found_bug: &'a AtomicBool,
}

impl<'a> LockBudCallbacks<'a> {
    pub fn new(options: Options, found_bug: &'a AtomicBool) -> Self {
        Self {
            options,
            file_name: String::new(),
            test_run: false,
            found_bug,
        }
    }
}

impl rustc_driver::Callbacks for LockBudCallbacks<'_> {
    fn config(&mut self, config: &mut rustc_interface::interface::Config) {
        self.file_name = "<rustc input>".to_owned();
        debug!("Processing input file: {}", self.file_name);
        if config.opts.test {
            debug!("in test only mode");
            // self.options.test_only = true;
        }
    }
    fn after_analysis(
        &mut self,
        compiler: &rustc_interface::interface::Compiler,
        tcx: TyCtxt<'_>,
    ) -> rustc_driver::Compilation {
        compiler.sess.dcx().abort_if_errors();
        if is_cargo_build_script(tcx.crate_name(LOCAL_CRATE).as_str()) {
            // No need to analyze a build script, but do generate code.
            return Compilation::Continue;
        }
        self.analyze_with_lockbud(compiler, tcx);
        if self.test_run {
            // We avoid code gen for test cases because LLVM is not used in a thread safe manner.
            Compilation::Stop
        } else {
            // Although LockBud is only a checker, cargo still needs code generation to work.
            Compilation::Continue
        }
    }
}

impl LockBudCallbacks<'_> {
    /// Print the reports in the configured format: the native JSON report
    /// array (default) or one complete SARIF 2.1.0 log (compact, single
    /// line, same log channel), followed by the human-readable stats line.
    fn emit_reports(&self, crate_name: &str, reports: &[Report]) {
        match self.options.format {
            OutputFormat::Json => {
                let j = serde_json::to_string_pretty(reports).unwrap();
                warn!("{}", j);
            }
            OutputFormat::Sarif => {
                let sarif = crate::sarif::reports_to_sarif(crate_name, reports);
                warn!(
                    "{}",
                    serde_json::to_string(&sarif).expect("SARIF log serializes")
                );
            }
        }
        warn!("{}", report_stats(crate_name, reports));
    }

    fn analyze_with_lockbud<'tcx>(&mut self, _compiler: &interface::Compiler, tcx: TyCtxt<'tcx>) {
        // Skip crates by names (white or black list).
        let crate_name = tcx.crate_name(LOCAL_CRATE).to_string();
        // Users specify package names (e.g. `foo-bar`), but rustc crate names
        // replace hyphens with underscores (e.g. `foo_bar`).
        let in_list = |names: &Vec<String>| {
            names
                .iter()
                .any(|name| name.replace('-', "_") == crate_name)
        };
        match &self.options.crate_name_list {
            CrateNameList::White(crates) if !crates.is_empty() && !in_list(crates) => return,
            CrateNameList::Black(crates) if in_list(crates) => return,
            _ => {}
        };
        if tcx.sess.opts.unstable_opts.no_codegen || !tcx.sess.opts.output_types.should_codegen() {
            return;
        }
        let cgus = tcx.collect_and_partition_mono_items(()).codegen_units;
        let instances: Vec<Instance<'tcx>> = cgus
            .iter()
            .flat_map(|cgu| {
                cgu.items().iter().filter_map(|(mono_item, _)| {
                    if let MonoItem::Fn(instance) = mono_item {
                        Some(*instance)
                    } else {
                        None
                    }
                })
            })
            .collect();
        let mut callgraph = CallGraph::new();
        let typing_env = TypingEnv::fully_monomorphized();
        callgraph.analyze(instances.clone(), tcx, typing_env);
        let mut alias_analysis = AliasAnalysis::new(tcx, &callgraph);
        match self.options.detector_kind {
            DetectorKind::Deadlock => {
                debug!("Detecting deadlock");
                let mut deadlock_detector = DeadlockDetector::new(tcx, typing_env);
                let reports = deadlock_detector.detect(&callgraph, &mut alias_analysis);
                if !reports.is_empty() {
                    self.found_bug
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.emit_reports(&crate_name, &reports);
                }
            }
            DetectorKind::AtomicityViolation => {
                debug!("Detecting atomicity violation");
                let mut atomicity_violation_detector = AtomicityViolationDetector::new(tcx);
                let reports = filter_std_reports(
                    atomicity_violation_detector.detect(&callgraph, &mut alias_analysis),
                );
                if !reports.is_empty() {
                    self.found_bug
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.emit_reports(&crate_name, &reports);
                }
            }
            DetectorKind::Memory => {
                debug!("Detecting memory bugs");
                let mut reports = {
                    let invalid_free_detector = InvalidFreeDetector::new(tcx);
                    invalid_free_detector.detect(&callgraph, &mut alias_analysis)
                };
                let reports2 = {
                    let use_after_free_detector = UseAfterFreeDetector::new(tcx);
                    use_after_free_detector.detect(&callgraph, &mut alias_analysis)
                };
                reports.extend(reports2);
                let reports = filter_std_reports(reports);
                if !reports.is_empty() {
                    self.found_bug
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.emit_reports(&crate_name, &reports);
                }
            }
            DetectorKind::All => {
                debug!("Detecting all bugs");
                let mut reports;
                {
                    let mut deadlock_detector = DeadlockDetector::new(tcx, typing_env);
                    reports = deadlock_detector.detect(&callgraph, &mut alias_analysis);
                }
                {
                    let mut atomicity_violation_detector = AtomicityViolationDetector::new(tcx);
                    reports.extend(filter_std_reports(
                        atomicity_violation_detector.detect(&callgraph, &mut alias_analysis),
                    ));
                }
                {
                    let invalid_free_detector = InvalidFreeDetector::new(tcx);
                    reports.extend(filter_std_reports(
                        invalid_free_detector.detect(&callgraph, &mut alias_analysis),
                    ));
                }
                {
                    let use_after_free_detector = UseAfterFreeDetector::new(tcx);
                    reports.extend(filter_std_reports(
                        use_after_free_detector.detect(&callgraph, &mut alias_analysis),
                    ));
                }
                if !reports.is_empty() {
                    self.found_bug
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.emit_reports(&crate_name, &reports);
                }
            }
            DetectorKind::Panic => {
                debug!("Detecting panic sites");
                let mut detector = PanicDetector::new(tcx);
                for instance in instances {
                    detector.detect(instance);
                }
                for (i, (k, v)) in detector.result().iter().enumerate() {
                    println!(
                        "PANIC[{}#{}]: {:?}: span[{:?}], outermost_span[{:?}], {:?}",
                        tcx.crate_name(LOCAL_CRATE),
                        i,
                        k,
                        v.0,
                        v.1,
                        v.2
                    );
                }
                for (panic_api, cnt) in detector.statistics() {
                    println!("{}: {:?}: {}", tcx.crate_name(LOCAL_CRATE), panic_api, cnt);
                }
            }
        }
    }
}

fn is_cargo_build_script(crate_name: &str) -> bool {
    crate_name.starts_with("build_script_") || crate_name.starts_with("metabuild_")
}

fn filter_std_reports(reports: Vec<Report>) -> Vec<Report> {
    reports
        .into_iter()
        .filter(|report| !report_is_from_std(report))
        .collect()
}

fn report_is_from_std(report: &Report) -> bool {
    match report {
        Report::AtomicityViolation(content) => {
            is_std_location(&content.diagnosis.atomic_reader)
                || is_std_location(&content.diagnosis.atomic_writer)
                || is_std_location(&content.diagnosis.fn_name)
        }
        Report::InvalidFree(content) | Report::UseAfterFree(content) => {
            is_std_location(&content.diagnosis)
        }
        _ => false,
    }
}

fn is_std_location(s: &str) -> bool {
    s.contains("/library/std/")
        || s.contains("/library/core/")
        || s.contains("/library/alloc/")
        || s.starts_with("library/std/")
        || s.starts_with("library/core/")
        || s.starts_with("library/alloc/")
        || s.starts_with("std::")
        || s.starts_with("core::")
        || s.starts_with("alloc::")
}

fn report_stats(crate_name: &str, reports: &[Report]) -> String {
    let (
        mut doublelock_probably,
        mut doublelock_possibly,
        mut conflictlock_probably,
        mut conflictlock_possibly,
        mut condvar_deadlock_probably,
        mut condvar_deadlock_possibly,
        mut atomicity_violation_possibly,
        mut invalid_free_possibly,
        mut use_after_free_possibly,
    ) = (0, 0, 0, 0, 0, 0, 0, 0, 0);
    for report in reports {
        match report {
            Report::DoubleLock(doublelock) => match doublelock.possibility.as_str() {
                "Probably" => doublelock_probably += 1,
                "Possibly" => doublelock_possibly += 1,
                _ => {}
            },
            Report::ConflictLock(conflictlock) => match conflictlock.possibility.as_str() {
                "Probably" => conflictlock_probably += 1,
                "Possibly" => conflictlock_possibly += 1,
                _ => {}
            },
            Report::CondvarDeadlock(condvar_deadlock) => {
                match condvar_deadlock.possibility.as_str() {
                    "Probably" => condvar_deadlock_probably += 1,
                    "Possibly" => condvar_deadlock_possibly += 1,
                    _ => {}
                }
            }
            Report::AtomicityViolation(_) => {
                atomicity_violation_possibly += 1;
            }
            Report::InvalidFree(_) => {
                invalid_free_possibly += 1;
            }
            Report::UseAfterFree(_) => {
                use_after_free_possibly += 1;
            }
        }
    }
    format!("crate {} contains bugs: {{ probably: {}, possibly: {} }}, conflictlock: {{ probably: {}, possibly: {} }}, condvar_deadlock: {{ probably: {}, possibly: {} }}, atomicity_violation: {{ possibly: {} }}, invalid_free: {{ possibly: {} }}, use_after_free: {{ possibly: {} }}", crate_name, doublelock_probably, doublelock_possibly, conflictlock_probably, conflictlock_possibly, condvar_deadlock_probably, condvar_deadlock_possibly, atomicity_violation_possibly, invalid_free_possibly, use_after_free_possibly)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detector::atomic::report::AtomicityViolationDiagnosis;
    use crate::detector::report::ReportContent;

    #[test]
    fn cargo_build_scripts_include_custom_file_stems() {
        for name in [
            "build_script_build",
            "build_script_builder",
            "build_script_main",
            "metabuild_example",
        ] {
            assert!(is_cargo_build_script(name), "{name}");
        }
        for name in ["mutex", "condvar", "kithara_platform"] {
            assert!(!is_cargo_build_script(name), "{name}");
        }
    }

    #[test]
    fn test_report_stats() {
        assert_eq!(report_stats("dummy", &[]), format!("crate {} contains bugs: {{ probably: {}, possibly: {} }}, conflictlock: {{ probably: {}, possibly: {} }}, condvar_deadlock: {{ probably: {}, possibly: {} }}, atomicity_violation: {{ possibly: {} }}, invalid_free: {{ possibly: {} }}, use_after_free: {{ possibly: {} }}", "dummy", 0, 0, 0, 0, 0, 0, 0, 0, 0));
    }

    #[test]
    fn test_report_is_from_std_for_atomicity_violation() {
        let report = Report::AtomicityViolation(ReportContent::new(
            "AtomicityViolation".to_owned(),
            "Possibly".to_owned(),
            AtomicityViolationDiagnosis {
                fn_name: "core::sync::atomic::AtomicBool::load".to_owned(),
                atomic_reader: "library/core/src/sync/atomic.rs:100:1".to_owned(),
                atomic_writer: "src/lib.rs:20:5".to_owned(),
                dep_kind: "Control".to_owned(),
            },
            "atomic::store is data/control dependent on atomic::load".to_owned(),
        ));

        assert!(report_is_from_std(&report));
    }

    #[test]
    fn test_report_is_from_std_for_memory_report() {
        let report = Report::UseAfterFree(ReportContent::new(
            "UseAfterFree".to_owned(),
            "Possibly".to_owned(),
            "Raw ptr at /rustc/hash/library/alloc/src/vec/mod.rs:1:1 escapes".to_owned(),
            "Raw ptr is used or escapes the current function after the pointed value is dropped"
                .to_owned(),
        ));

        assert!(report_is_from_std(&report));
    }

    #[test]
    fn test_filter_std_reports_keeps_project_reports() {
        let report = Report::InvalidFree(ReportContent::new(
            "InvalidFree".to_owned(),
            "Possibly".to_owned(),
            "src/main.rs:10:5".to_owned(),
            "Call mem::uninitialized() or MaybeUninit::uninit() followed by assume_init() without actually write on not simple types".to_owned(),
        ));

        assert_eq!(filter_std_reports(vec![report]).len(), 1);
    }
}
