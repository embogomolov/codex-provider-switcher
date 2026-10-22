use crate::{
    app::{self, Settings},
    engine::Result,
    migrate::{Plan, PlanFile},
    platform,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const RESERVE: u64 = 16 * 1024 * 1024;
const REPORT: &str = ".provider-switch.diagnostic.json";

#[derive(Serialize)]
struct SpaceCheck {
    volume: PathBuf,
    staged_bytes: u64,
    required_bytes: u64,
    available_bytes: Option<u64>,
    queried_unix_ms: u128,
    error: Option<String>,
}
impl SpaceCheck {
    fn failed(&self) -> bool {
        self.available_bytes.is_none_or(|n| n < self.required_bytes)
    }
}

fn space_checks(
    needed: &BTreeMap<PathBuf, u64>,
    query: impl Fn(&Path) -> Result<u64>,
) -> Result<Vec<SpaceCheck>> {
    needed
        .iter()
        .map(|(volume, &bytes)| {
            let result = query(volume);
            Ok(SpaceCheck {
                volume: volume.clone(),
                staged_bytes: bytes,
                required_bytes: bytes
                    .checked_add(RESERVE)
                    .ok_or("Space requirement overflow")?,
                available_bytes: result.as_ref().ok().copied(),
                queried_unix_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
                error: result.err().map(|e| e.to_string()),
            })
        })
        .collect()
}

fn command_output(program: &str, args: &[&std::ffi::OsStr]) -> Value {
    let mut command = Command::new(program);
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    match command.output() {
        Ok(output) => json!({
            "success": output.status.success(),
            "exit_code": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout).trim(),
            "stderr": String::from_utf8_lossy(&output.stderr).trim(),
            "stdout_base64": std::str::from_utf8(&output.stdout).is_err().then(||STANDARD.encode(&output.stdout)),
            "stderr_base64": std::str::from_utf8(&output.stderr).is_err().then(||STANDARD.encode(&output.stderr)),
        }),
        Err(error) => json!({"success":false,"error":error.to_string()}),
    }
}

fn executable() -> Value {
    match std::env::current_exe() {
        Ok(path) => {
            let metadata = fs::metadata(&path);
            #[cfg(windows)]
            let hash = command_output(
                "certutil.exe",
                &["-hashfile".as_ref(), path.as_os_str(), "SHA256".as_ref()],
            );
            #[cfg(target_os = "macos")]
            let hash = command_output(
                "/usr/bin/shasum",
                &["-a".as_ref(), "256".as_ref(), path.as_os_str()],
            );
            let sha256 = hash["stdout"].as_str().and_then(|text| {
                text.split_whitespace()
                    .find(|word| word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit()))
            });
            #[cfg(windows)]
            let compatibility = ["HKCU\\Software\\Microsoft\\Windows NT\\CurrentVersion\\AppCompatFlags\\Layers",
                "HKLM\\Software\\Microsoft\\Windows NT\\CurrentVersion\\AppCompatFlags\\Layers"]
                .map(|key|json!({"registry_key":key,"query":command_output("reg.exe",&["query".as_ref(),key.as_ref(),"/v".as_ref(),path.as_os_str()])}));
            #[cfg(not(windows))]
            let compatibility = Value::Null;
            json!({
                "path":path,
                "size":metadata.as_ref().ok().map(|m| m.len()),
                "modified_unix_ms":metadata.ok().and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d|d.as_millis()),
                "sha256_command": hash,
                "sha256":sha256,"compatibility":compatibility,
            })
        }
        Err(error) => json!({"error":error.to_string()}),
    }
}

fn report(
    settings: &Settings,
    plan: &Plan,
    files: &[PlanFile],
    ids: &HashSet<String>,
    provider: &str,
    selection: Option<&Value>,
    checks: &[SpaceCheck],
) -> Result<Value> {
    let directories: BTreeSet<_> = files
        .iter()
        .filter(|f| !f.inplace)
        .filter_map(|f| Path::new(&f.path).parent())
        .collect();
    let paths: BTreeSet<_> = directories
        .into_iter()
        .chain(checks.iter().map(|check| check.volume.as_path()))
        .collect();
    let probes: Vec<_> = paths
        .iter()
        .map(|path| {
            json!({
                "path":path,"details":platform::space_diagnostics(path),
            })
        })
        .collect();
    let file_records: Vec<_> = files
        .iter()
        .map(|file| {
            Ok(json!({
                "path":file.path,"thread_id":file.physical,"stamp":file.stamp,
                "staged_bytes":if file.inplace {0} else if file.bounded {file.map(file.stamp.size)?.min(crate::transfer::BATCH)} else {file.map(file.stamp.size)?},
                "bounded_transfer":file.bounded,"output_bytes":file.map(file.stamp.size)?,
                "allocation":match platform::allocated_bytes(Path::new(&file.path)) { Ok(bytes)=>json!({"bytes":bytes}),Err(error)=>json!({"error":error.to_string()}) },
                "inplace":file.inplace,"patch_count":file.patches.len(),
                "patch_lengths":file.patches.iter().map(|p|json!({
                    "start":p.start,"end":p.end,"old":p.old.len(),"new":p.new.len(),
                })).collect::<Vec<_>>(),
            }))
        })
        .collect::<Result<_>>()?;
    let rows: Vec<_> = plan
        .rows
        .iter()
        .map(|row| {
            json!({
                "id":row.id,"model_provider":row.model_provider,"rollout_path":row.rollout_path,
                "archived":row.archived,"history_mode":row.history_mode,
            })
        })
        .collect();
    let changed: HashSet<_> = files.iter().map(|file| file.physical.as_str()).collect();
    let referenced: Vec<_> = plan
        .files
        .iter()
        .filter(|file| !changed.contains(file.physical.as_str()))
        .map(|file| json!({"path":file.path,"thread_id":file.physical,"stamp":file.stamp}))
        .collect();
    #[cfg(windows)]
    let identity = command_output(
        "whoami.exe",
        &[
            "/user".as_ref(),
            "/fo".as_ref(),
            "csv".as_ref(),
            "/nh".as_ref(),
        ],
    );
    #[cfg(target_os = "macos")]
    let identity = command_output("/usr/bin/id", &[]);
    #[cfg(windows)]
    let os_version = command_output("cmd.exe", &["/d".as_ref(), "/c".as_ref(), "ver".as_ref()]);
    #[cfg(target_os = "macos")]
    let os_version = command_output("/usr/bin/sw_vers", &[]);
    Ok(json!({
        "schema_version":1,"stage":"space_preflight","unix_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        "version":env!("CARGO_PKG_VERSION"),"os":std::env::consts::OS,"arch":std::env::consts::ARCH,
        "pointer_bits":usize::BITS,"pid":std::process::id(),"thread":format!("{:?}",std::thread::current().id()),
        "executable":executable(),"identity":identity,"process":platform::process_diagnostics(),
        "os_version":os_version,
        "compat_layer":std::env::var_os("__COMPAT_LAYER"),
        "codex_home":settings.home,"sqlite_home":settings.database,"cwd":std::env::current_dir().ok(),
        "codex_home_env":std::env::var_os("CODEX_HOME"),"sqlite_home_env":std::env::var_os("CODEX_SQLITE_HOME"),
        "requested_ids":ids.iter().collect::<BTreeSet<_>>(),"provider":provider,
        "selection":selection,"groups":plan.groups,"rows":rows,"files":file_records,
        "referenced_files":referenced,
        "index_updates":plan.indices.len(),"reserve_bytes":RESERVE,
        "checks":checks,"secondary_probes":probes,
    }))
}

fn save(home: &Path, report: &Value) -> Result<PathBuf> {
    let raw = serde_json::to_vec_pretty(report)?;
    let primary = home.join(REPORT);
    if let Err(first) = app::atomic_write(&primary, &raw) {
        let fallback = std::env::temp_dir().join(format!(
            "codex-provider-switcher-diagnostic-{}.json",
            std::process::id()
        ));
        app::atomic_write(&fallback, &raw).map_err(|second| {
            format!(
                "{}: {first}; {}: {second}",
                primary.display(),
                fallback.display()
            )
        })?;
        return Ok(fallback);
    }
    Ok(primary)
}

pub fn check_space(
    settings: &Settings,
    plan: &Plan,
    files: &[PlanFile],
    ids: &HashSet<String>,
    provider: &str,
    selection: Option<&Value>,
    needed: &BTreeMap<PathBuf, u64>,
) -> Result<()> {
    let checks = space_checks(needed, platform::available_space)?;
    if let Some(failure) = checks.iter().find(|check| check.failed()) {
        let details = report(settings, plan, files, ids, provider, selection, &checks)
            .and_then(|report| save(&settings.home, &report));
        let details = match details {
            Ok(path) => format!("Report: {}", path.display()),
            Err(error) => format!("Could not save report: {error}"),
        };
        let reason = match failure.available_bytes {
            Some(available) => format!(
                "Insufficient free space on {}: need {} bytes, available {available} bytes.",
                failure.volume.display(),
                failure.required_bytes
            ),
            None => format!(
                "Cannot query free space on {}: {}.",
                failure.volume.display(),
                failure.error.as_deref().unwrap_or("Unknown error")
            ),
        };
        return Err(format!("{reason} {details}").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn space_check_keeps_full_width_values_and_query_errors() {
        let needed = BTreeMap::from([(PathBuf::from("volume"), 2_328_742)]);
        let checks = space_checks(&needed, |_| Ok(10_118_230_016)).unwrap();
        assert_eq!(checks[0].required_bytes, 19_105_958);
        assert!(!checks[0].failed());
        assert!(!space_checks(&needed, |_| Ok(19_105_958)).unwrap()[0].failed());
        assert!(space_checks(&needed, |_| Ok(19_105_957)).unwrap()[0].failed());
        let errors = space_checks(
            &needed,
            |_| Err(std::io::Error::from_raw_os_error(5).into()),
        )
        .unwrap();
        assert!(errors[0].failed());
        assert!(errors[0].available_bytes.is_none());
        assert!(errors[0].error.is_some());
    }

    #[test]
    fn report_omits_credentials_content_and_titles_and_survives_home_write_failure() {
        let home = std::env::temp_dir().join(format!(
            "switcher-report-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&home).unwrap();
        let settings = Settings {
            home: home.clone(),
            database: home.clone(),
            providers: vec!["openai".into()],
            raw: b"api_key = 'private-key-must-not-leak'".to_vec(),
            new_provider: None,
            update_default: false,
        };
        let row = serde_json::from_value(
            json!({"id":"selected","model_provider":"openai","rollout_path":"fixture.jsonl",
            "archived":0,"history_mode":"paginated","label":"private-title-must-not-leak"}),
        )
        .unwrap();
        let file: PlanFile = serde_json::from_value(
            json!({"path":"fixture.jsonl","physical":"selected","size":32,
            "mtime":0,"atime":0,"links":1,"inplace":true,
            "patches":[{"start":0,"end":7,"old":"cHJpdmF0ZQ==","new":"Y29udGVudA=="}]}),
        )
        .unwrap();
        let plan = Plan {
            files: vec![file.clone()],
            indices: vec![],
            rows: vec![row],
            groups: 1,
            config_new: settings.raw.clone(),
        };
        let ids = HashSet::from(["selected".into()]);
        let checks = space_checks(&BTreeMap::from([(home.clone(), 2_328_742)]), |_| Ok(0)).unwrap();
        let value = report(
            &settings,
            &plan,
            &[file],
            &ids,
            "openai",
            Some(&json!({"interface":"tui","highlighted_id":"other"})),
            &checks,
        )
        .unwrap();
        let text = serde_json::to_string(&value).unwrap();
        for forbidden in [
            "private-key-must-not-leak",
            "private-title-must-not-leak",
            "cHJpdmF0ZQ==",
            "Y29udGVudA==",
        ] {
            assert!(!text.contains(forbidden));
        }
        assert_eq!(value["checks"][0]["available_bytes"], 0);
        assert_eq!(value["checks"][0]["required_bytes"], 19_105_958);
        assert_eq!(value["requested_ids"], json!(["selected"]));
        assert_eq!(value["selection"]["highlighted_id"], "other");
        let primary = save(&home, &value).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&primary).unwrap()).unwrap(),
            value
        );
        fs::remove_file(&primary).unwrap();
        fs::create_dir(&primary).unwrap();
        let fallback = save(&home, &value).unwrap();
        assert_ne!(fallback, primary);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&fallback).unwrap()).unwrap(),
            value
        );
        fs::remove_file(fallback).unwrap();
        fs::remove_file(primary.with_extension("provider-tmp")).unwrap();
        fs::remove_dir(primary).unwrap();
        fs::remove_dir(home).unwrap();
    }
}
