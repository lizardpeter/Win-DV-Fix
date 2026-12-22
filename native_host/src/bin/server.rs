use std::{
    env,
    fs,
    io::{self, IsTerminal, Write},
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::Duration,
};

#[cfg(windows)]
use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{digest, rand::{SecureRandom, SystemRandom}};

#[cfg(windows)]
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Storage::FileSystem::{REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW},
        System::{
            Console::{
                CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT,
                CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
            },
            JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
        },
    },
};

use falkordb_native_host::{
    Engine,
    diagnostics::{self, ObservedAllocator},
    api::{ApiConfig, serve_api},
    mcp::OAUTH_BUILD_ID,
    server::{GraphCatalog, ServerConfig, TlsConfig, serve_with_catalog},
};

const OPENAI_TUNNEL_RUNTIME_VERSION: &str = "0.0.15";
const PORTABLE_STATE_DIR: &str = "FalkorDB";

#[global_allocator]
static OBSERVED_ALLOCATOR: ObservedAllocator = ObservedAllocator;

#[cfg(windows)]
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(control: u32) -> i32 {
    match control {
        CTRL_C_EVENT
        | CTRL_BREAK_EVENT
        | CTRL_CLOSE_EVENT
        | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
            1
        }
        _ => 0,
    }
}

#[cfg(windows)]
fn install_graceful_shutdown(catalog: Arc<GraphCatalog>) -> Result<(), String> {
    let registered = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) };
    if registered == 0 {
        eprintln!(
            "Windows console shutdown handler unavailable: {}. WAL durability remains active.",
            io::Error::last_os_error()
        );
        return Ok(());
    }

    thread::spawn(move || {
        loop {
            if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }

        eprintln!("Shutdown requested; checkpointing graph WALs before exit...");
        let mut failed = false;
        for (name, result) in catalog.checkpoint_large_wals(1) {
            match result {
                Ok(path) => eprintln!(
                    "shutdown checkpoint completed for graph {name:?} at {}",
                    path.display()
                ),
                Err(err) => {
                    failed = true;
                    eprintln!("shutdown checkpoint failed for graph {name:?}: {err}");
                }
            }
        }

        if let Some(host) = falkordb_native_host::plugin_host::get() {
            host.save_images(Duration::ZERO);
        }

        if failed {
            eprintln!(
                "One or more shutdown checkpoints failed; durable WAL files remain available for restart recovery."
            );
            std::process::exit(1);
        }

        eprintln!("All pending graph WALs checkpointed; exiting cleanly.");
        std::process::exit(0);
    });

    Ok(())
}

#[cfg(not(windows))]
fn install_graceful_shutdown(_catalog: Arc<GraphCatalog>) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
static OPENAI_TUNNEL_RUNTIME: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/tunnel-client-runtime.exe"
));

#[cfg(windows)]
static OPENAI_TUNNEL_LICENSE: &str = include_str!(concat!(
    env!("OUT_DIR"),
    "/openai-tunnel-LICENSE.txt"
));

#[cfg(windows)]
static OPENAI_TUNNEL_NOTICE: &str = include_str!(concat!(
    env!("OUT_DIR"),
    "/openai-tunnel-NOTICE.txt"
));

fn generate_oauth_pairing_code() -> Result<String, String> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 24];
    rng.fill(&mut bytes)
        .map_err(|_| "generate OAuth pairing code: secure random generator failed".to_string())?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn executable_root() -> Result<PathBuf, String> {
    let exe = env::current_exe()
        .map_err(|e| format!("resolve executable path: {e}"))?;
    let parent = exe
        .parent()
        .ok_or_else(|| format!("executable has no parent directory: {}", exe.display()))?;
    parent
        .canonicalize()
        .map_err(|e| format!("canonicalize executable directory {}: {e}", parent.display()))
}

fn prepare_portable_state_root(executable_dir: &Path) -> Result<PathBuf, String> {
    let requested = executable_dir.join(PORTABLE_STATE_DIR);
    fs::create_dir_all(&requested)
        .map_err(|e| format!("create portable state directory {}: {e}", requested.display()))?;

    let resolved = requested
        .canonicalize()
        .map_err(|e| format!("canonicalize portable state directory {}: {e}", requested.display()))?;

    // Portable mode must never be redirected through a pre-existing symlink,
    // junction, or other reparse-point to storage outside the EXE directory.
    // Requiring the canonical directory to remain the direct FalkorDB child also
    // keeps the runtime layout predictable and prevents silent redirection.
    if resolved.parent() != Some(executable_dir)
        || resolved.file_name().and_then(|name| name.to_str()) != Some(PORTABLE_STATE_DIR)
    {
        return Err(format!(
            "portable state directory must resolve to {} but resolved to {}; remove any symlink/junction/reparse-point and retry",
            requested.display(),
            resolved.display()
        ));
    }

    Ok(resolved)
}

fn migrate_legacy_portable_layout(executable_dir: &Path, state_root: &Path) -> Result<(), String> {
    const LEGACY_DIRS: &[&str] = &[
        "data",
        "logs",
        "tls",
        "tmp",
        "pycache",
        "imports",
        "exports",
        "migration",
        "cache",
        "config",
        "profile",
    ];

    for relative in LEGACY_DIRS {
        let source = executable_dir.join(relative);
        if !source.exists() {
            continue;
        }

        let destination = state_root.join(relative);
        if destination.exists() {
            if *relative == "data" {
                return Err(format!(
                    "ambiguous portable upgrade: both legacy graph data {} and new graph data {} exist; refusing to choose one automatically",
                    source.display(),
                    destination.display()
                ));
            }
            eprintln!(
                "Legacy portable path {} was not moved because {} already exists.",
                source.display(),
                destination.display()
            );
            continue;
        }

        fs::rename(&source, &destination).map_err(|e| {
            format!(
                "migrate legacy portable path {} -> {}: {e}",
                source.display(),
                destination.display()
            )
        })?;
        eprintln!(
            "Migrated legacy portable state {} -> {}",
            source.display(),
            destination.display()
        );
    }

    let legacy_secrets = executable_dir.join("falkordb-secrets.txt");
    let new_secrets = state_root.join("falkordb-secrets.txt");
    if legacy_secrets.exists() && !new_secrets.exists() {
        fs::rename(&legacy_secrets, &new_secrets).map_err(|e| {
            format!(
                "migrate legacy secrets file {} -> {}: {e}",
                legacy_secrets.display(),
                new_secrets.display()
            )
        })?;
        eprintln!(
            "Migrated legacy secrets file into {}",
            new_secrets.display()
        );
    } else if legacy_secrets.exists() && new_secrets.exists() {
        return Err(format!(
            "ambiguous portable upgrade: both legacy secrets {} and new secrets {} exist; refusing to choose credentials automatically",
            legacy_secrets.display(),
            new_secrets.display()
        ));
    }

    Ok(())
}

fn portable_path(root: &Path, raw: impl AsRef<Path>, label: &str) -> Result<PathBuf, String> {
    let raw = raw.as_ref();
    if raw.is_absolute() {
        return Err(format!(
            "{label} must be relative in --portable mode; all runtime files must remain below {}",
            root.display()
        ));
    }
    if raw.components().any(|component| matches!(
        component,
        Component::ParentDir | Component::RootDir | Component::Prefix(_)
    )) {
        return Err(format!(
            "{label} may not escape the executable folder in --portable mode: {}",
            raw.display()
        ));
    }

    let candidate = root.join(raw);

    // Reject pre-existing symlink/junction/reparse-point chains that redirect
    // an apparently local path outside the package. Check every existing
    // prefix so this also protects a not-yet-created final data directory.
    let relative = candidate
        .strip_prefix(root)
        .map_err(|_| format!("{label} escaped the executable folder"))?;
    let mut prefix = root.to_path_buf();
    for component in relative.components() {
        prefix.push(component.as_os_str());
        if prefix.exists() {
            let resolved = prefix.canonicalize().map_err(|e| {
                format!("canonicalize portable path {}: {e}", prefix.display())
            })?;
            if !resolved.starts_with(root) {
                return Err(format!(
                    "{label} resolves outside the executable folder in --portable mode: {} -> {}",
                    prefix.display(),
                    resolved.display()
                ));
            }
        }
    }

    Ok(candidate)
}

#[derive(Default)]
struct LocalSecrets {
    password: Option<String>,
    viewer_password: Option<String>,
    api_token: Option<String>,
    api_read_token: Option<String>,
    openai_tunnel_id: Option<String>,
    openai_tunnel_api_key: Option<String>,
}

fn unquote_secret_value(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if (bytes[0] == b'"' && bytes[value.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[value.len() - 1] == b'\'')
        {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

fn parse_secret_assignment(line: &str) -> Option<(String, String)> {
    let line = line.trim_start_matches('\u{feff}').trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
        return None;
    }
    let (raw_name, raw_value) = line.split_once('=')?;
    let mut name = raw_name.trim();
    if let Some(rest) = name.strip_prefix("set ") {
        name = rest.trim();
    }
    if let Some(rest) = name.strip_prefix("$env:") {
        name = rest.trim();
    }
    match name {
        "FALKORDB_PASSWORD"
        | "FALKORDB_VIEWER_PASSWORD"
        | "FALKORDB_API_TOKEN"
        | "FALKORDB_API_READ_TOKEN"
        | "OPENAI_TUNNEL_ID"
        | "OPENAI_TUNNEL_API_KEY" => {
            Some((name.to_string(), unquote_secret_value(raw_value)))
        }
        _ => None,
    }
}

fn load_local_secrets(root: &Path) -> Result<LocalSecrets, String> {
    let path = root.join("falkordb-secrets.txt");
    if !path.exists() {
        return Ok(LocalSecrets::default());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("read local secrets file {}: {e}", path.display()))?;
    let mut secrets = LocalSecrets::default();
    for line in text.lines() {
        let Some((name, value)) = parse_secret_assignment(line) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        match name.as_str() {
            "FALKORDB_PASSWORD" => secrets.password = Some(value),
            "FALKORDB_VIEWER_PASSWORD" => secrets.viewer_password = Some(value),
            "FALKORDB_API_TOKEN" => secrets.api_token = Some(value),
            "FALKORDB_API_READ_TOKEN" => secrets.api_read_token = Some(value),
            "OPENAI_TUNNEL_ID" => secrets.openai_tunnel_id = Some(value),
            "OPENAI_TUNNEL_API_KEY" => secrets.openai_tunnel_api_key = Some(value),
            _ => {}
        }
    }
    Ok(secrets)
}


fn atomic_write_local_secret_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    let rng = SystemRandom::new();
    let mut temp = None;
    let mut file = None;
    for _ in 0..8 {
        let mut nonce = [0u8; 16];
        rng.fill(&mut nonce)
            .map_err(|_| "generate temporary secret filename".to_string())?;
        let candidate = path.with_extension(format!(
            "tmp-{}",
            URL_SAFE_NO_PAD.encode(nonce)
        ));
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&candidate)
        {
            Ok(opened) => {
                temp = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "create temporary secret file {}: {err}",
                    candidate.display()
                ));
            }
        }
    }
    let temp = temp.ok_or_else(|| "could not allocate a unique temporary secret file".to_string())?;
    {
        let mut file = file.expect("temporary secret file must accompany its path");
        file.write_all(contents)
            .map_err(|e| format!("write temporary secret file {}: {e}", temp.display()))?;
        file.sync_all()
            .map_err(|e| format!("sync temporary secret file {}: {e}", temp.display()))?;
    }

    #[cfg(windows)]
    {
        if path.exists() {
            let target = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<_>>();
            let replacement = temp
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<_>>();
            let ok = unsafe {
                ReplaceFileW(
                    target.as_ptr(),
                    replacement.as_ptr(),
                    std::ptr::null(),
                    REPLACEFILE_IGNORE_MERGE_ERRORS,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                let _ = fs::remove_file(&temp);
                return Err(format!(
                    "atomically replace local secrets file {}: {err}",
                    path.display()
                ));
            }
            return Ok(());
        }
    }

    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "install local secrets file {}: {err}",
            path.display()
        ));
    }
    Ok(())
}

fn persist_openai_tunnel_credentials(
    root: &Path,
    tunnel_id: &str,
    api_key: &str,
) -> Result<(), String> {
    let path = root.join("falkordb-secrets.txt");
    let existing = if path.exists() {
        fs::read_to_string(&path)
            .map_err(|e| format!("read local secrets file {}: {e}", path.display()))?
    } else {
        String::new()
    };

    let mut lines = Vec::new();
    for line in existing.lines() {
        let skip = parse_secret_assignment(line).is_some_and(|(name, _)| {
            matches!(name.as_str(), "OPENAI_TUNNEL_ID" | "OPENAI_TUNNEL_API_KEY")
        });
        if !skip {
            lines.push(line.to_string());
        }
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines.push(format!("OPENAI_TUNNEL_ID={tunnel_id}"));
    lines.push(format!("OPENAI_TUNNEL_API_KEY={api_key}"));
    lines.push(String::new());

    atomic_write_local_secret_file(&path, lines.join("\r\n").as_bytes())
        .map_err(|e| format!("write OpenAI tunnel credentials to {}: {e}", path.display()))
}

fn maybe_first_run_tunnel_setup(
    root: &Path,
    current_id: Option<String>,
    current_key: Option<String>,
) -> Result<(Option<String>, Option<String>), String> {
    if current_id.is_some() && current_key.is_some() {
        return Ok((current_id, current_key));
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok((current_id, current_key));
    }

    println!();
    println!("OpenAI Secure MCP Tunnel first-time setup.");
    println!("Paste the tunnel ID and runtime API key once; server.exe will save them");
    println!("inside its local portable state and start the embedded tunnel automatically.");
    println!("Press Enter at the tunnel ID prompt to skip setup for now.");
    println!();

    let tunnel_id = if let Some(value) = current_id {
        value
    } else {
        print!("OpenAI tunnel ID (tunnel_...): ");
        io::stdout().flush().map_err(|e| format!("flush tunnel prompt: {e}"))?;
        let mut value = String::new();
        io::stdin()
            .read_line(&mut value)
            .map_err(|e| format!("read tunnel ID: {e}"))?;
        let value = value.trim().to_string();
        if value.is_empty() {
            return Ok((None, current_key));
        }
        value
    };

    let api_key = if let Some(value) = current_key {
        value
    } else {
        let value = rpassword::prompt_password("OpenAI runtime API key: ")
            .map_err(|e| format!("read OpenAI runtime API key: {e}"))?;
        let value = value.trim().to_string();
        if value.is_empty() {
            return Ok((Some(tunnel_id), None));
        }
        value
    };

    persist_openai_tunnel_credentials(root, &tunnel_id, &api_key)?;
    println!("Saved OpenAI tunnel configuration to falkordb-secrets.txt.");
    Ok((Some(tunnel_id), Some(api_key)))
}

#[cfg(windows)]
fn materialize_embedded_tunnel_runtime() -> Result<PathBuf, String> {
    let path = env::temp_dir().join(format!(
        "falkordb-openai-tunnel-runtime-v{OPENAI_TUNNEL_RUNTIME_VERSION}.exe"
    ));
    let expected = digest::digest(&digest::SHA256, OPENAI_TUNNEL_RUNTIME);
    let valid_existing = fs::read(&path)
        .ok()
        .map(|bytes| digest::digest(&digest::SHA256, &bytes))
        .is_some_and(|actual| actual.as_ref() == expected.as_ref());

    if !valid_existing {
        let temp = path.with_extension(format!("exe.new-{}", std::process::id()));
        fs::write(&temp, OPENAI_TUNNEL_RUNTIME)
            .map_err(|e| format!("write embedded OpenAI tunnel runtime {}: {e}", temp.display()))?;
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&temp, &path).map_err(|e| {
            format!(
                "install embedded OpenAI tunnel runtime {} -> {}: {e}",
                temp.display(),
                path.display()
            )
        })?;
    }
    Ok(path)
}

#[cfg(windows)]
fn attach_child_kill_job(child: &Child) -> Result<HANDLE, String> {
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(format!(
                "CreateJobObjectW failed: {}",
                io::Error::last_os_error()
            ));
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            let err = io::Error::last_os_error();
            CloseHandle(job);
            return Err(format!("SetInformationJobObject failed: {err}"));
        }

        let process = child.as_raw_handle() as HANDLE;
        if AssignProcessToJobObject(job, process) == 0 {
            let err = io::Error::last_os_error();
            CloseHandle(job);
            return Err(format!("AssignProcessToJobObject failed: {err}"));
        }
        Ok(job)
    }
}

#[cfg(windows)]
fn start_embedded_openai_tunnel(
    tunnel_id: String,
    api_key: String,
    local_token: String,
    bind: SocketAddr,
) -> Result<(), String> {
    let runtime = materialize_embedded_tunnel_runtime()?;
    let mcp_url = format!("http://{bind}/mcp");
    eprintln!(
        "Embedded OpenAI Secure MCP Tunnel runtime v{OPENAI_TUNNEL_RUNTIME_VERSION} enabled for {mcp_url}"
    );

    thread::spawn(move || loop {
        let local_auth = format!("Bearer {local_token}");
        let mut command = Command::new(&runtime);
        command
            .arg("run")
            .arg("--health.listen-addr")
            .arg("127.0.0.1:18445")
            .arg("--log.level")
            .arg("info")
            .arg("--log.format")
            .arg("struct-text")
            .env("CONTROL_PLANE_TUNNEL_ID", &tunnel_id)
            .env("CONTROL_PLANE_API_KEY", &api_key)
            .env("MCP_SERVER_URL", &mcp_url)
            .env("MCP_STARTUP_WAIT_TIMEOUT", "30s")
            .env("FALKORDB_TUNNEL_LOCAL_AUTH", &local_auth)
            .env(
                "MCP_EXTRA_HEADERS",
                "Authorization: env:FALKORDB_TUNNEL_LOCAL_AUTH",
            )
            .env(
                "MCP_DISCOVERY_EXTRA_HEADERS",
                "Authorization: env:FALKORDB_TUNNEL_LOCAL_AUTH",
            )
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        match command.spawn() {
            Ok(mut child) => {
                let job = match attach_child_kill_job(&child) {
                    Ok(job) => Some(job),
                    Err(err) => {
                        eprintln!("OpenAI tunnel child containment failed: {err}");
                        let _ = child.kill();
                        None
                    }
                };
                if job.is_some() {
                    match child.wait() {
                        Ok(status) => eprintln!(
                            "Embedded OpenAI tunnel exited with {status}; restarting in 5 seconds"
                        ),
                        Err(err) => eprintln!(
                            "Embedded OpenAI tunnel wait failed: {err}; restarting in 5 seconds"
                        ),
                    }
                }
                if let Some(job) = job {
                    unsafe {
                        CloseHandle(job);
                    }
                }
            }
            Err(err) => eprintln!(
                "Could not start embedded OpenAI tunnel runtime {}: {err}",
                runtime.display()
            ),
        }
        thread::sleep(Duration::from_secs(5));
    });

    Ok(())
}

#[cfg(not(windows))]
fn start_embedded_openai_tunnel(
    _tunnel_id: String,
    _api_key: String,
    _local_token: String,
    _bind: SocketAddr,
) -> Result<(), String> {
    Err("embedded OpenAI tunnel runtime is available only on Windows".to_string())
}

fn portable_enabled_from_env() -> bool {
    env::var("FALKORDB_PORTABLE")
        .ok()
        .map(|value| {
            let value = value.trim();
            !value.is_empty()
                && value != "0"
                && !value.eq_ignore_ascii_case("false")
                && !value.eq_ignore_ascii_case("no")
        })
        .unwrap_or(true)
}

fn configure_portable_process(root: &Path) -> Result<(), String> {
    let local_dirs = [
        "data",
        "logs",
        "tls",
        "tmp",
        "pycache",
        "imports",
        "exports",
        "migration",
        "cache",
        "config",
        "profile",
        "profile/AppData/Roaming",
        "profile/AppData/Local",
    ];
    for relative in local_dirs {
        let path = root.join(relative);
        fs::create_dir_all(&path)
            .map_err(|e| format!("create portable directory {}: {e}", path.display()))?;

        // create_dir_all succeeds when the final component is an existing
        // junction/symlink. Canonicalize every runtime directory afterward so
        // a legacy reparse point cannot redirect portable state outside root.
        let resolved = path
            .canonicalize()
            .map_err(|e| format!("canonicalize portable directory {}: {e}", path.display()))?;
        if !resolved.starts_with(root) {
            return Err(format!(
                "portable directory resolves outside {}: {} -> {}",
                root.display(),
                path.display(),
                resolved.display()
            ));
        }
    }

    env::set_current_dir(root).map_err(|e| {
        format!(
            "set portable working directory to {}: {e}",
            root.display()
        )
    })?;

    let tmp = root.join("tmp");
    let profile = root.join("profile");
    let roaming = profile.join("AppData/Roaming");
    let local = profile.join("AppData/Local");
    let cache = root.join("cache");
    let config = root.join("config");
    let pycache = root.join("pycache");

    // SAFETY: portable-process environment is configured before Engine::init
    // starts the FalkorDB threadpool or any other worker threads.
    unsafe {
        env::set_var("FALKORDB_PORTABLE_ROOT", root);
        if env::var_os("FALKORDB_DATA_DIR").is_none() {
            env::set_var("FALKORDB_DATA_DIR", "data");
        }
        let import_dir = match env::var_os("FALKORDB_IMPORT_DIR") {
            Some(value) if !value.is_empty() => {
                portable_path(root, PathBuf::from(value), "FALKORDB_IMPORT_DIR")?
            }
            _ => root.join("imports"),
        };
        env::set_var("FALKORDB_IMPORT_DIR", import_dir);
        env::set_var("TEMP", &tmp);
        env::set_var("TMP", &tmp);
        env::set_var("HOME", &profile);
        env::set_var("USERPROFILE", &profile);
        env::set_var("APPDATA", &roaming);
        env::set_var("LOCALAPPDATA", &local);
        env::set_var("XDG_CACHE_HOME", &cache);
        env::set_var("XDG_CONFIG_HOME", &config);
        env::set_var("PIP_CACHE_DIR", cache.join("pip"));
        env::set_var("PYTHONPYCACHEPREFIX", &pycache);
        env::set_var("PYTHONDONTWRITEBYTECODE", "1");
        env::set_var("PYTHONNOUSERSITE", "1");
        env::set_var("PYTHONPATH", "");
    }

    Ok(())
}

fn main() -> Result<(), String> {
    let cli_args: Vec<String> = env::args().skip(1).collect();
    let force_portable = cli_args.iter().any(|arg| arg == "--portable");
    let force_non_portable = cli_args.iter().any(|arg| arg == "--no-portable");
    if force_portable && force_non_portable {
        return Err("--portable and --no-portable may not be used together".to_string());
    }

    let informational_invocation = cli_args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--help" | "-h" | "--embedded-tunnel-runtime-version" | "--third-party-licenses"
        )
    });

    let portable = if informational_invocation {
        false
    } else if force_portable {
        true
    } else if force_non_portable {
        false
    } else {
        portable_enabled_from_env()
    };

    let executable_dir = executable_root()?;
    let portable_root = if portable {
        Some(prepare_portable_state_root(&executable_dir)?)
    } else {
        None
    };
    if let Some(root) = &portable_root {
        migrate_legacy_portable_layout(&executable_dir, root)?;
        configure_portable_process(root)?;
    }

    // Diagnostics have exactly one permitted destination: beside server.exe,
    // in FalkorDB/logs (even when --no-portable was explicitly requested).
    // Canonical-path verification prevents an existing junction redirecting
    // logs to the Windows profile or another drive.
    let log_dir = executable_dir.join(PORTABLE_STATE_DIR).join("logs");
    fs::create_dir_all(&log_dir)
        .map_err(|err| format!("create install-local log directory: {err}"))?;
    let resolved_log_dir = log_dir.canonicalize()
        .map_err(|err| format!("resolve install-local log directory: {err}"))?;
    if !resolved_log_dir.starts_with(&executable_dir) {
        return Err("diagnostics directory escapes the server installation".to_string());
    }
    diagnostics::install(&resolved_log_dir)?;

    let secrets_root = portable_root.as_deref().unwrap_or(&executable_dir);
    if let Some(root) = &portable_root {
        // If a legacy secrets path was a symlink/reparse point, migration may
        // have moved the link itself. Reject it before reading credentials.
        let _ = portable_path(
            root,
            "falkordb-secrets.txt",
            "portable secrets file",
        )?;
    }
    let local_secrets = load_local_secrets(secrets_root)?;

    let _engine = Engine::init()?;

    let mut config = ServerConfig::default();
    if let Some(root) = &portable_root {
        config.data_dir = root.join("data");
    }
    if let Ok(data_dir) = env::var("FALKORDB_DATA_DIR") {
        if !data_dir.is_empty() {
            config.data_dir = if let Some(root) = &portable_root {
                portable_path(root, data_dir, "FALKORDB_DATA_DIR")?
            } else {
                PathBuf::from(data_dir)
            };
        }
    }
    if let Ok(password) = env::var("FALKORDB_PASSWORD") {
        if !password.is_empty() {
            config.password = Some(password);
        }
    }
    if config.password.is_none() {
        config.password = local_secrets.password.clone();
    }
    if let Ok(username) = env::var("FALKORDB_USERNAME") {
        if !username.is_empty() {
            config.username = username;
        }
    }
    if let Ok(username) = env::var("FALKORDB_VIEWER_USERNAME") {
        if !username.is_empty() {
            config.viewer_username = username;
        }
    }
    config.viewer_password = env::var("FALKORDB_VIEWER_PASSWORD")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| local_secrets.viewer_password.clone());

    let resolve_env_path = |name: &str| -> Result<Option<PathBuf>, String> {
        let Some(value) = env::var_os(name) else {
            return Ok(None);
        };
        if value.is_empty() {
            return Ok(None);
        }
        Ok(Some(if let Some(root) = &portable_root {
            portable_path(root, PathBuf::from(value), name)?
        } else {
            PathBuf::from(value)
        }))
    };

    let mut tls_cert = resolve_env_path("FALKORDB_TLS_CERT")?;
    let mut tls_key = resolve_env_path("FALKORDB_TLS_KEY")?;
    let mut tls_client_ca = resolve_env_path("FALKORDB_TLS_CLIENT_CA")?;

    let mut api_bind: Option<SocketAddr> = env::var("FALKORDB_API_BIND")
        .ok()
        .map(|v| {
            v.parse::<SocketAddr>()
                .map_err(|e| format!("invalid FALKORDB_API_BIND {v:?}: {e}"))
        })
        .transpose()?;
    let mut tunnel_mcp_bind: Option<SocketAddr> = env::var("FALKORDB_TUNNEL_MCP_BIND")
        .ok()
        .map(|v| {
            v.parse::<SocketAddr>()
                .map_err(|e| format!("invalid FALKORDB_TUNNEL_MCP_BIND {v:?}: {e}"))
        })
        .transpose()?;
    let mut api_token = env::var("FALKORDB_API_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| local_secrets.api_token.clone());
    let mut api_read_token = env::var("FALKORDB_API_READ_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| local_secrets.api_read_token.clone());
    let mut openai_tunnel_id = env::var("CONTROL_PLANE_TUNNEL_ID")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| env::var("OPENAI_TUNNEL_ID").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| local_secrets.openai_tunnel_id.clone());
    let mut openai_tunnel_api_key = env::var("CONTROL_PLANE_API_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| env::var("OPENAI_TUNNEL_API_KEY").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| local_secrets.openai_tunnel_api_key.clone());
    let embedded_tunnel_disabled = env::var("FALKORDB_DISABLE_OPENAI_TUNNEL")
        .ok()
        .is_some_and(|value| {
            let value = value.trim();
            !value.is_empty()
                && value != "0"
                && !value.eq_ignore_ascii_case("false")
                && !value.eq_ignore_ascii_case("no")
        });
    let mut api_allow_plaintext_remote = false;
    let mut api_allow_unauthenticated_remote = false;

    let mut checkpoint_wal_mb: u64 = env::var("FALKORDB_CHECKPOINT_WAL_MB")
        .ok()
        .map(|v| {
            v.parse::<u64>()
                .map_err(|e| format!("invalid FALKORDB_CHECKPOINT_WAL_MB {v:?}: {e}"))
        })
        .transpose()?
        .unwrap_or(256);

    // A configured API credential implies a localhost API even when no bind
    // was specified, making the ChatGPT surface easy to enable safely.
    if api_bind.is_none() && (api_token.is_some() || api_read_token.is_some()) {
        api_bind = Some("127.0.0.1:8443".parse().expect("valid default API bind"));
    }
    if tunnel_mcp_bind.is_none() && api_token.is_some() {
        tunnel_mcp_bind = Some(
            "127.0.0.1:18444"
                .parse()
                .expect("valid default Secure MCP Tunnel bind"),
        );
    }

    let mut args = cli_args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => {
                let value = args.next().ok_or_else(|| "--bind requires HOST:PORT".to_string())?;
                config.bind = value
                    .parse::<SocketAddr>()
                    .map_err(|e| format!("invalid --bind {value:?}: {e}"))?;
            }
            "--port" => {
                let value = args.next().ok_or_else(|| "--port requires a number".to_string())?;
                let port = value.parse::<u16>().map_err(|e| format!("invalid --port: {e}"))?;
                config.bind.set_port(port);
            }
            "--portable" | "--no-portable" => {}
            "--embedded-tunnel-runtime-version" => {
                #[cfg(windows)]
                {
                    let runtime = materialize_embedded_tunnel_runtime()?;
                    let output = Command::new(&runtime)
                        .arg("--version")
                        .output()
                        .map_err(|e| format!("run embedded OpenAI tunnel runtime --version: {e}"))?;
                    if !output.status.success() {
                        return Err(format!(
                            "embedded OpenAI tunnel runtime --version failed with {}",
                            output.status
                        ));
                    }
                    print!("{}", String::from_utf8_lossy(&output.stdout));
                    eprint!("{}", String::from_utf8_lossy(&output.stderr));
                    return Ok(());
                }
                #[cfg(not(windows))]
                {
                    return Err("embedded tunnel runtime is available only on Windows".to_string());
                }
            }
            "--data-dir" => {
                let value = args.next().ok_or_else(|| "--data-dir requires a path".to_string())?;
                config.data_dir = if let Some(root) = &portable_root {
                    portable_path(root, value, "--data-dir")?
                } else {
                    PathBuf::from(value)
                };
            }
            "--username" => {
                config.username = args.next().ok_or_else(|| "--username requires a value".to_string())?;
            }
            "--password" => {
                config.password = Some(args.next().ok_or_else(|| "--password requires a value".to_string())?);
            }
            "--viewer-username" => {
                config.viewer_username = args
                    .next()
                    .ok_or_else(|| "--viewer-username requires a value".to_string())?;
            }
            "--viewer-password" => {
                config.viewer_password = Some(
                    args.next()
                        .ok_or_else(|| "--viewer-password requires a value".to_string())?,
                );
            }
            "--tls-cert" => {
                let value = args.next().ok_or_else(|| "--tls-cert requires a PEM path".to_string())?;
                tls_cert = Some(if let Some(root) = &portable_root {
                    portable_path(root, value, "--tls-cert")?
                } else {
                    PathBuf::from(value)
                });
            }
            "--tls-key" => {
                let value = args.next().ok_or_else(|| "--tls-key requires a PEM path".to_string())?;
                tls_key = Some(if let Some(root) = &portable_root {
                    portable_path(root, value, "--tls-key")?
                } else {
                    PathBuf::from(value)
                });
            }
            "--tls-client-ca" => {
                let value = args.next().ok_or_else(|| "--tls-client-ca requires a PEM path".to_string())?;
                tls_client_ca = Some(if let Some(root) = &portable_root {
                    portable_path(root, value, "--tls-client-ca")?
                } else {
                    PathBuf::from(value)
                });
            }
            "--allow-plaintext-remote" => {
                config.allow_plaintext_remote = true;
            }
            "--allow-unauthenticated-remote" => {
                config.allow_unauthenticated_remote = true;
            }
            "--api-bind" => {
                let value = args.next().ok_or_else(|| "--api-bind requires HOST:PORT".to_string())?;
                api_bind = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|e| format!("invalid --api-bind {value:?}: {e}"))?,
                );
            }
            "--tunnel-mcp-bind" => {
                let value = args.next().ok_or_else(|| "--tunnel-mcp-bind requires HOST:PORT".to_string())?;
                let bind = value
                    .parse::<SocketAddr>()
                    .map_err(|e| format!("invalid --tunnel-mcp-bind {value:?}: {e}"))?;
                if !bind.ip().is_loopback() {
                    return Err("--tunnel-mcp-bind must use a loopback address".to_string());
                }
                tunnel_mcp_bind = Some(bind);
            }
            "--third-party-licenses" => {
                #[cfg(windows)]
                {
                    println!("OpenAI Secure MCP Tunnel runtime v{OPENAI_TUNNEL_RUNTIME_VERSION}");
                    println!();
                    print!("{OPENAI_TUNNEL_NOTICE}");
                    println!();
                    print!("{OPENAI_TUNNEL_LICENSE}");
                    return Ok(());
                }
                #[cfg(not(windows))]
                {
                    return Err("embedded tunnel runtime is available only on Windows".to_string());
                }
            }
            "--api-token" => {
                api_token = Some(
                    args.next()
                        .ok_or_else(|| "--api-token requires a value".to_string())?,
                );
            }
            "--api-read-token" => {
                api_read_token = Some(
                    args.next()
                        .ok_or_else(|| "--api-read-token requires a value".to_string())?,
                );
            }
            "--api-allow-plaintext-remote" => {
                api_allow_plaintext_remote = true;
            }
            "--api-allow-unauthenticated-remote" => {
                api_allow_unauthenticated_remote = true;
            }
            "--checkpoint-wal-mb" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--checkpoint-wal-mb requires a number".to_string())?;
                checkpoint_wal_mb = value
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --checkpoint-wal-mb: {e}"))?;
            }
            "--help" | "-h" => {
                println!(r#"falkordb-native-server

USAGE:
  falkordb-native-server [OPTIONS]

PORTABLE STORAGE (DEFAULT):
  server.exe runs in portable mode by default. Runtime state is kept under
  .\FalkorDB beside the executable, so the application folder stays clean.
  --portable                       Explicitly enable the default portable mode.
  --no-portable                    Opt out for advanced/service deployments.
                                   Env: FALKORDB_PORTABLE=0 also opts out.
  --embedded-tunnel-runtime-version
                                   Print the version of the OpenAI tunnel runtime
                                   embedded inside this server.exe and exit.
  --third-party-licenses           Print embedded OpenAI tunnel NOTICE/license.
                                   In portable mode, relative data/TLS paths are
                                   rooted under .\FalkorDB and cannot escape it.

RESP/FalkorDB OPTIONS:
  --bind HOST:PORT                 RESP bind address (default 127.0.0.1:6379)
  --port PORT                      Override RESP port
  --data-dir PATH                  Persistent graph data directory
                                   (portable default: .\FalkorDB\data)
                                   Env: FALKORDB_DATA_DIR
  --username USER                  RESP admin username (default: default)
  --password PASSWORD              RESP admin password (or FALKORDB_PASSWORD)
  --viewer-username USER           Read-only Browser username (default: viewer)
                                   Env: FALKORDB_VIEWER_USERNAME
  --viewer-password PASSWORD       Read-only Browser password
                                   Env: FALKORDB_VIEWER_PASSWORD
  --tls-cert PATH                  PEM server certificate/chain (or FALKORDB_TLS_CERT)
  --tls-key PATH                   PEM private key (or FALKORDB_TLS_KEY)
  --tls-client-ca PATH             Require RESP mTLS clients signed by this PEM CA
  --allow-plaintext-remote         Permit non-loopback RESP without TLS
  --allow-unauthenticated-remote   Permit non-loopback RESP without AUTH

CHATGPT HTTPS API OPTIONS:
  --api-bind HOST:PORT             Enable API listener, e.g. 0.0.0.0:8443
  --api-token TOKEN                Read/write Bearer token (or FALKORDB_API_TOKEN)
  --api-read-token TOKEN           Optional read-only Bearer token
  --tunnel-mcp-bind HOST:PORT      Override the loopback-only MCP backend for
                                   OpenAI Secure MCP Tunnel.
                                   Default with FALKORDB_API_TOKEN: 127.0.0.1:18444
                                   Env: FALKORDB_TUNNEL_MCP_BIND
                                   server.exe embeds and starts the OpenAI tunnel.
                                   First interactive run can save tunnel ID/key
                                   to falkordb-secrets.txt.
  --api-allow-plaintext-remote     Permit non-loopback API without TLS
  --api-allow-unauthenticated-remote
                                   Permit non-loopback API without Bearer auth

DURABILITY OPTIONS:
  --checkpoint-wal-mb MB           Auto-checkpoint each graph when its WAL reaches
                                   this size (default 256; env FALKORDB_CHECKPOINT_WAL_MB)
  Windows Ctrl+C/console close      Checkpoint pending graph WALs before exit.

The HTTPS API reuses --tls-cert/--tls-key for server TLS but does not require
the RESP client certificate. This permits standard HTTPS Bearer-token clients,
including a ChatGPT custom integration.
"#);
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if !embedded_tunnel_disabled && tunnel_mcp_bind.is_some() && api_token.is_some() {
        (openai_tunnel_id, openai_tunnel_api_key) = maybe_first_run_tunnel_setup(
            secrets_root,
            openai_tunnel_id,
            openai_tunnel_api_key,
        )?;
    }

    let shared_tls = match (tls_cert, tls_key) {
        (Some(cert_path), Some(key_path)) => Some((cert_path, key_path)),
        (None, None) if tls_client_ca.is_none() => None,
        (None, None) => {
            return Err("--tls-client-ca requires --tls-cert and --tls-key".to_string());
        }
        _ => {
            return Err("--tls-cert and --tls-key must be provided together".to_string());
        }
    };

    if let Some((cert_path, key_path)) = &shared_tls {
        config.tls = Some(TlsConfig {
            cert_path: cert_path.clone(),
            key_path: key_path.clone(),
            client_ca_path: tls_client_ca,
        });
    }

    let catalog = Arc::new(GraphCatalog::open(&config.data_dir)?);
    install_graceful_shutdown(Arc::clone(&catalog))?;

    if checkpoint_wal_mb > 0 {
        let checkpoint_catalog = Arc::clone(&catalog);
        let threshold_bytes = checkpoint_wal_mb.saturating_mul(1024 * 1024);
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(60));
            for (name, result) in checkpoint_catalog.checkpoint_large_wals(threshold_bytes) {
                match result {
                    Ok(path) => eprintln!(
                        "checkpointed graph {name:?} at {}",
                        path.display()
                    ),
                    Err(err) => eprintln!(
                        "automatic checkpoint failed for graph {name:?}: {err}"
                    ),
                }
            }
        });
    }

    if let Some(bind) = tunnel_mcp_bind {
        if !bind.ip().is_loopback() {
            return Err("Secure MCP Tunnel backend must bind to loopback only".to_string());
        }
        let Some(local_token) = api_token.clone() else {
            return Err(
                "Secure MCP Tunnel backend requires FALKORDB_API_TOKEN/--api-token for the local tunnel hop"
                    .to_string(),
            );
        };

        let tunnel_config = ApiConfig {
            bind,
            read_write_token: Some(local_token.clone()),
            read_only_token: None,
            viewer_username: config.viewer_username.clone(),
            viewer_password: None,
            oauth_owner_secret: None,
            oauth_owner_secret_fallbacks: Vec::new(),
            oauth_pairing_code: None,
            allow_unauthenticated_remote: false,
            allow_plaintext_remote: false,
            tunnel_mode: true,
            tls: None,
        };
        tunnel_config.validate()?;

        eprintln!(
            "FalkorDB Secure MCP Tunnel backend listening on http://{bind}/mcp (loopback-only, local Bearer protected)"
        );
        let tunnel_catalog = Arc::clone(&catalog);
        thread::spawn(move || {
            if let Err(err) = serve_api(tunnel_config, tunnel_catalog) {
                eprintln!("Secure MCP Tunnel backend stopped: {err}");
            }
        });

        if !embedded_tunnel_disabled {
            match (openai_tunnel_id.clone(), openai_tunnel_api_key.clone()) {
                (Some(tunnel_id), Some(tunnel_api_key)) => {
                    start_embedded_openai_tunnel(
                        tunnel_id,
                        tunnel_api_key,
                        local_token,
                        bind,
                    )?;
                }
                _ => {
                    eprintln!(
                        "Embedded OpenAI tunnel is not configured yet; run server.exe interactively once to enter the tunnel ID/runtime API key, or set OPENAI_TUNNEL_ID and OPENAI_TUNNEL_API_KEY."
                    );
                }
            }
        }
    }

    if let Some(bind) = api_bind {
        let oauth_pairing_code = generate_oauth_pairing_code()?;
        eprintln!("FalkorDB OAuth build: {OAUTH_BUILD_ID}");
        eprintln!(
            "OAuth pairing code (valid until this server restarts): {oauth_pairing_code}"
        );

        let mut oauth_owner_secret_fallbacks = Vec::new();
        for candidate in [
            local_secrets.password.as_ref(),
            local_secrets.api_token.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !candidate.is_empty()
                && config.password.as_deref() != Some(candidate.as_str())
                && api_token.as_deref() != Some(candidate.as_str())
                && !oauth_owner_secret_fallbacks.iter().any(|existing| existing == candidate)
            {
                oauth_owner_secret_fallbacks.push(candidate.clone());
            }
        }

        let api_config = ApiConfig {
            bind,
            read_write_token: api_token,
            read_only_token: api_read_token,
            viewer_username: config.viewer_username.clone(),
            viewer_password: config.viewer_password.clone(),
            oauth_owner_secret: config.password.clone(),
            oauth_owner_secret_fallbacks,
            oauth_pairing_code: Some(oauth_pairing_code),
            allow_unauthenticated_remote: api_allow_unauthenticated_remote,
            allow_plaintext_remote: api_allow_plaintext_remote,
            tunnel_mode: false,
            tls: shared_tls.as_ref().map(|(cert_path, key_path)| TlsConfig {
                cert_path: cert_path.clone(),
                key_path: key_path.clone(),
                // ChatGPT/custom HTTPS integrations use ordinary server TLS +
                // Bearer auth, not the RESP listener's optional client cert.
                client_ca_path: None,
            }),
        };
        api_config.validate()?;

        let api_catalog = Arc::clone(&catalog);
        thread::spawn(move || {
            if let Err(err) = serve_api(api_config, api_catalog) {
                eprintln!("ChatGPT HTTPS API stopped: {err}");
            }
        });
    }

    serve_with_catalog(config, catalog)
}
