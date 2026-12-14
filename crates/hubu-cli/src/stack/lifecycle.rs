use super::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    net::{TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const RUNTIME_STATE_SCHEMA_VERSION: u32 = 1;
const STATUS_SCHEMA_VERSION: u32 = 1;
const STATE_FILE: &str = "launcher-state.json";
const DEFAULT_LOG_LINES: usize = 200;
const MAX_LOG_LINES: usize = 10_000;
const MAX_LOG_READ_BYTES: u64 = 4 * 1024 * 1024;
const HUBU_STDERR_LOG: &str = "hubu-server.stderr.log";
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(100);
const STOP_GRACE_FLOOR: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RuntimeState {
    schema_version: u32,
    profile: PathBuf,
    generation_id: String,
    launch_id: String,
    processes: BTreeMap<String, OwnedProcess>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnedProcess {
    component: String,
    pid: u32,
    process_identity: String,
    binary: PathBuf,
    config: PathBuf,
    config_digest: String,
    generation_id: String,
    log_file: PathBuf,
    started_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordedProcessState {
    Running,
    Exited,
    IdentityMismatch,
}

#[derive(Clone, Debug, Serialize)]
struct StackStatusReport {
    schema_version: u32,
    profile: PathBuf,
    classification: String,
    mode: Option<&'static str>,
    executor: Option<&'static str>,
    generation_id: Option<String>,
    source_or_render_drift: bool,
    restart_impact: Vec<String>,
    components: Vec<ComponentStatus>,
    temporal: TemporalStatus,
    unified_mcp: UnifiedMcpStatus,
    commands: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
struct ComponentStatus {
    component: &'static str,
    ownership: &'static str,
    lifecycle: &'static str,
    ready: bool,
    pid: Option<u32>,
    log_file: Option<PathBuf>,
    guidance: String,
}

#[derive(Clone, Debug, Serialize)]
struct TemporalStatus {
    ownership: &'static str,
    ui_url: Option<String>,
    namespace: Option<String>,
    task_queue: Option<String>,
    worker_ready: bool,
}

#[derive(Clone, Debug, Serialize)]
struct UnifiedMcpStatus {
    lifecycle: &'static str,
    compatible: bool,
    guidance: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ComponentSelection {
    Hubu,
    Gongbu,
    All,
}

pub(super) fn start(mut args: Vec<String>, hubu_home: &Path) -> Result<()> {
    if take_help(&mut args) {
        print_start_help();
        return Ok(());
    }
    let profile = take_profile(&mut args, hubu_home)?;
    ensure_no_args(args)?;
    let _lock = acquire_lifecycle_lock(&profile)?;
    start_profile(&profile)
}

pub(super) fn status(mut args: Vec<String>, hubu_home: &Path) -> Result<()> {
    if take_help(&mut args) {
        print_status_help();
        return Ok(());
    }
    let json_output = take_flag(&mut args, "--json");
    let profile = take_profile(&mut args, hubu_home)?;
    ensure_no_args(args)?;
    let report = inspect_status(&profile)?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_status(&report);
    }
    Ok(())
}

pub(super) fn logs(mut args: Vec<String>, hubu_home: &Path) -> Result<()> {
    if take_help(&mut args) {
        print_logs_help();
        return Ok(());
    }
    let component = take_value(&mut args, "--component")?
        .as_deref()
        .map(parse_component)
        .transpose()?
        .unwrap_or(ComponentSelection::All);
    let execution_id = take_value(&mut args, "--execution-id")?;
    let lines = take_value(&mut args, "--lines")?
        .map(|value| value.parse::<usize>().context("--lines must be an integer"))
        .transpose()?
        .unwrap_or(DEFAULT_LOG_LINES);
    if lines == 0 || lines > MAX_LOG_LINES {
        bail!("--lines must be between 1 and {MAX_LOG_LINES}");
    }
    let profile = take_profile(&mut args, hubu_home)?;
    ensure_no_args(args)?;
    print_logs(&profile, component, execution_id.as_deref(), lines)
}

pub(super) fn stop(mut args: Vec<String>, hubu_home: &Path) -> Result<()> {
    if take_help(&mut args) {
        print_stop_help();
        return Ok(());
    }
    let forget_stale = take_flag(&mut args, "--forget-stale");
    let profile = take_profile(&mut args, hubu_home)?;
    ensure_no_args(args)?;
    let _lock = acquire_lifecycle_lock(&profile)?;
    stop_profile(&profile, ComponentSelection::All, forget_stale)
}

fn inspect_status(profile: &Path) -> Result<StackStatusReport> {
    let stack = read_toml::<StackSource>(&profile.join("stack.toml")).ok();
    let manifest = read_active_manifest(profile).ok();
    let state = read_runtime_state(profile)?;
    let doctor = doctor::inspect_profile(profile);
    let mut components = vec![component_status(
        "hubu-server",
        "hubu",
        stack
            .as_ref()
            .and_then(|value| value.hubu.as_ref())
            .and_then(|value| value.ownership),
        doctor.component_ready("hubu"),
        state.as_ref(),
    )];
    components.push(component_status(
        "gongbu-server",
        "gongbu",
        stack
            .as_ref()
            .and_then(|value| value.gongbu.as_ref())
            .and_then(|value| value.ownership),
        doctor.component_ready("gongbu"),
        state.as_ref(),
    ));
    let temporal = stack.as_ref().and_then(|value| value.temporal.as_ref());
    let gongbu_ownership = stack
        .as_ref()
        .and_then(|value| value.gongbu.as_ref())
        .and_then(|value| value.ownership);
    let profile_arg = shell_display(profile);
    let mut commands = BTreeMap::from([
        (
            "doctor".into(),
            format!("hubu stack doctor --profile {profile_arg}"),
        ),
        (
            "start".into(),
            format!("hubu stack start --profile {profile_arg}"),
        ),
        (
            "stop".into(),
            format!("hubu stack stop --profile {profile_arg}"),
        ),
        (
            "logs".into(),
            format!("hubu stack logs --profile {profile_arg}"),
        ),
        (
            "codex_init".into(),
            format!("hubu init codex --stack-profile {profile_arg}"),
        ),
    ]);
    commands.insert(
        "temporal_workflows".into(),
        temporal_workflow_command(temporal, gongbu_ownership),
    );
    commands.insert(
        "artifact_retrieval".into(),
        "use the authenticated Gongbu artifact endpoint for the execution artifact id".into(),
    );
    let generation_id = manifest.as_ref().map(|value| value.generation_id.clone());
    let source_or_render_drift = manifest.as_ref().is_none_or(|value| {
        source_digests(profile)
            .map(|digests| digests != value.source_digests)
            .unwrap_or(true)
    });
    let restart_impact = match (stack.as_ref(), manifest.as_ref(), state.as_ref()) {
        (Some(stack), Some(manifest), Some(state)) => {
            required_restart_plan(profile, stack, manifest, state)
                .unwrap_or_else(|_| manifest.restart_impact.clone())
        }
        _ => Vec::new(),
    };
    Ok(StackStatusReport {
        schema_version: STATUS_SCHEMA_VERSION,
        profile: profile.to_path_buf(),
        classification: classification_name(doctor.classification).into(),
        mode: stack.as_ref().map(|value| value.mode.id()),
        executor: stack.as_ref().map(|_| "gongbu"),
        generation_id,
        source_or_render_drift,
        restart_impact,
        components,
        temporal: TemporalStatus {
            ownership: match (
                stack.as_ref().map(|value| value.mode),
                gongbu_ownership,
                temporal.and_then(|value| value.mode),
            ) {
                (_, Some(Ownership::External), _) => "external_gongbu",
                (_, _, Some(TemporalMode::ManagedLocal)) => "gongbu_managed_local",
                (_, _, Some(TemporalMode::External)) => "external_temporal",
                _ => "unconfigured",
            },
            ui_url: temporal.and_then(|value| {
                value.ui_url.clone().or_else(|| {
                    (value.mode == Some(TemporalMode::ManagedLocal))
                        .then(|| format!("http://127.0.0.1:{}", value.ui_port.unwrap_or(8233)))
                })
            }),
            namespace: temporal.and_then(|value| value.namespace.clone()),
            task_queue: temporal.and_then(|value| value.task_queue.clone()),
            worker_ready: doctor.component_ready("gongbu"),
        },
        unified_mcp: UnifiedMcpStatus {
            lifecycle: "client_owned",
            compatible: doctor.check_passed("client_handoff_compatible"),
            guidance: format!("hubu init codex --stack-profile {profile_arg}"),
        },
        commands,
    })
}

fn component_status(
    state_key: &str,
    component: &'static str,
    ownership: Option<Ownership>,
    ready: bool,
    runtime: Option<&RuntimeState>,
) -> ComponentStatus {
    if ownership.is_none() {
        return ComponentStatus {
            component,
            ownership: "unconfigured",
            lifecycle: "unconfigured",
            ready,
            pid: None,
            log_file: None,
            guidance: "complete and validate stack.toml before lifecycle management".into(),
        };
    }
    if ownership == Some(Ownership::External) {
        return ComponentStatus {
            component,
            ownership: "external",
            lifecycle: if ready {
                "external_ready"
            } else {
                "external_unavailable"
            },
            ready,
            pid: None,
            log_file: None,
            guidance: "lifecycle and logs remain the external operator's responsibility".into(),
        };
    }
    let process = runtime.and_then(|value| value.processes.get(state_key));
    let (lifecycle, pid, log_file, guidance) = match process {
        Some(process)
            if recorded_process_state(process) == RecordedProcessState::Running && ready =>
        {
            (
                "owned_running",
                Some(process.pid),
                Some(process.log_file.clone()),
                "this profile may stop the recorded process".into(),
            )
        }
        Some(process) => match recorded_process_state(process) {
            RecordedProcessState::Running => (
                "owned_unhealthy",
                Some(process.pid),
                Some(process.log_file.clone()),
                "run stack stop, then stack start, to recover the managed stack".into(),
            ),
            RecordedProcessState::Exited => (
                "owned_exited",
                Some(process.pid),
                Some(process.log_file.clone()),
                "run stack stop, then stack start, to recover the managed stack".into(),
            ),
            RecordedProcessState::IdentityMismatch => (
                "stale_identity",
                Some(process.pid),
                Some(process.log_file.clone()),
                "run stack stop --forget-stale after confirming the recorded process is no longer owned".into(),
            ),
        },
        None if ready => (
            "compatible_unowned",
            None,
            None,
            "a compatible pre-existing process is running and will not be signalled".into(),
        ),
        None => (
            "stopped",
            None,
            None,
            "run stack start to launch this managed component".into(),
        ),
    };
    ComponentStatus {
        component,
        ownership: "managed",
        lifecycle,
        ready,
        pid,
        log_file,
        guidance,
    }
}

fn print_status(report: &StackStatusReport) {
    print!("{}", render_status(crate::terminal::stdout(), report));
}

fn render_status(style: crate::terminal::TerminalStyle, report: &StackStatusReport) -> String {
    let mut output = String::new();
    writeln!(output, "{}", style.title("Hubu stack status")).unwrap();
    writeln!(output).unwrap();
    writeln!(output, "{}", style.heading("Summary")).unwrap();
    write_status_field(
        &mut output,
        style,
        "Profile",
        style.accent(report.profile.display()),
    );
    write_status_field(&mut output, style, "Mode", report.mode.unwrap_or("invalid"));
    write_status_field(
        &mut output,
        style,
        "Executor",
        report.executor.unwrap_or("unconfigured"),
    );
    write_status_field(
        &mut output,
        style,
        "Classification",
        style.semantic(&report.classification),
    );
    write_status_field(
        &mut output,
        style,
        "Generation",
        report
            .generation_id
            .as_deref()
            .map(|value| style.accent(value))
            .unwrap_or_else(|| style.muted("not rendered")),
    );
    write_status_field(
        &mut output,
        style,
        "Source/render drift",
        if report.source_or_render_drift {
            style.warning("yes")
        } else {
            style.success("no")
        },
    );
    write_status_field(
        &mut output,
        style,
        "Restart impact",
        if report.restart_impact.is_empty() {
            style.muted("none")
        } else {
            style.warning(report.restart_impact.join(", "))
        },
    );

    writeln!(output).unwrap();
    writeln!(output, "{}", style.heading("Components")).unwrap();
    for component in &report.components {
        writeln!(output, "  {}", style.heading(component.component)).unwrap();
        write_nested_status_field(
            &mut output,
            style,
            "Ownership",
            style.semantic(component.ownership),
        );
        write_nested_status_field(
            &mut output,
            style,
            "Lifecycle",
            lifecycle_display(style, component.lifecycle),
        );
        write_nested_status_field(
            &mut output,
            style,
            "Ready",
            readiness_display(style, component.ready, component.lifecycle),
        );
        if let Some(pid) = component.pid {
            write_nested_status_field(&mut output, style, "PID", style.accent(pid));
        }
        if let Some(path) = &component.log_file {
            write_nested_status_field(&mut output, style, "Log", style.muted(path.display()));
        }
        write_nested_status_field(&mut output, style, "Guidance", &component.guidance);
    }

    writeln!(output).unwrap();
    writeln!(output, "{}", style.heading("Temporal")).unwrap();
    write_status_field(
        &mut output,
        style,
        "Ownership",
        style.semantic(report.temporal.ownership),
    );
    write_status_field(
        &mut output,
        style,
        "Worker ready",
        readiness_display(
            style,
            report.temporal.worker_ready,
            report
                .components
                .iter()
                .find(|component| component.component == "gongbu")
                .map(|component| component.lifecycle)
                .unwrap_or(report.temporal.ownership),
        ),
    );
    write_status_field(
        &mut output,
        style,
        "Namespace",
        report
            .temporal
            .namespace
            .as_deref()
            .map(|value| style.accent(value))
            .unwrap_or_else(|| style.muted("unknown")),
    );
    write_status_field(
        &mut output,
        style,
        "Task queue",
        report
            .temporal
            .task_queue
            .as_deref()
            .map(|value| style.accent(value))
            .unwrap_or_else(|| style.muted("unknown")),
    );
    write_status_field(
        &mut output,
        style,
        "UI",
        report
            .temporal
            .ui_url
            .as_deref()
            .map(|value| style.command(value))
            .unwrap_or_else(|| style.muted("not configured")),
    );

    writeln!(output).unwrap();
    writeln!(output, "{}", style.heading("Unified MCP")).unwrap();
    write_status_field(
        &mut output,
        style,
        "Lifecycle",
        style.semantic(report.unified_mcp.lifecycle),
    );
    write_status_field(
        &mut output,
        style,
        "Compatible",
        compatibility_display(
            style,
            report.unified_mcp.compatible,
            report.generation_id.is_some(),
        ),
    );
    write_status_field(
        &mut output,
        style,
        "Guidance",
        style.command(&report.unified_mcp.guidance),
    );

    writeln!(output).unwrap();
    writeln!(output, "{}", style.heading("Suggested commands")).unwrap();
    let width = report.commands.keys().map(String::len).max().unwrap_or(0);
    for (name, command) in &report.commands {
        let name = format!("{name:<width$}");
        writeln!(
            output,
            "  {}  {}",
            style.label(name),
            style.command(command)
        )
        .unwrap();
    }
    output
}

fn write_status_field(
    output: &mut String,
    style: crate::terminal::TerminalStyle,
    label: &str,
    value: impl std::fmt::Display,
) {
    let label = format!("{label:<20}");
    writeln!(output, "  {}  {value}", style.label(label)).unwrap();
}

fn write_nested_status_field(
    output: &mut String,
    style: crate::terminal::TerminalStyle,
    label: &str,
    value: impl std::fmt::Display,
) {
    let label = format!("{label:<16}");
    writeln!(output, "    {}  {value}", style.label(label)).unwrap();
}

fn lifecycle_display(style: crate::terminal::TerminalStyle, lifecycle: &str) -> String {
    match lifecycle {
        "owned_running" | "external_ready" | "compatible_unowned" => style.success(lifecycle),
        "owned_unhealthy" | "owned_exited" | "stale_identity" | "external_unavailable" => {
            style.error(lifecycle)
        }
        "stopped" | "unconfigured" => style.muted(lifecycle),
        _ => style.semantic(lifecycle),
    }
}

fn readiness_display(
    style: crate::terminal::TerminalStyle,
    ready: bool,
    lifecycle: &str,
) -> String {
    if ready {
        style.success("yes")
    } else if matches!(lifecycle, "stopped" | "unconfigured") {
        style.muted("no")
    } else {
        style.error("no")
    }
}

fn compatibility_display(
    style: crate::terminal::TerminalStyle,
    compatible: bool,
    rendered: bool,
) -> String {
    if compatible {
        style.success("yes")
    } else if rendered {
        style.error("no")
    } else {
        style.muted("no")
    }
}

fn print_logs(
    profile: &Path,
    selection: ComponentSelection,
    execution_id: Option<&str>,
    lines: usize,
) -> Result<()> {
    let style = crate::terminal::stdout();
    let stack = read_toml::<StackSource>(&profile.join("stack.toml")).ok();
    let state = read_runtime_state(profile)?;
    let manifest = read_active_manifest(profile).ok();
    let selected = selected_components(selection);
    let mut printed = false;
    for (state_key, label, ownership) in [
        (
            "hubu-server",
            "hubu",
            stack
                .as_ref()
                .and_then(|value| value.hubu.as_ref())
                .and_then(|value| value.ownership),
        ),
        (
            "gongbu-server",
            "gongbu",
            stack
                .as_ref()
                .and_then(|value| value.gongbu.as_ref())
                .and_then(|value| value.ownership),
        ),
    ] {
        if !selected.contains(state_key) {
            continue;
        }
        if ownership == Some(Ownership::External) {
            println!(
                "{}: {}",
                style.heading(label),
                style.muted("external logs remain the external operator's responsibility")
            );
            continue;
        }
        let Some(path) = state
            .as_ref()
            .and_then(|value| value.processes.get(state_key))
            .map(|value| value.log_file.as_path())
        else {
            println!(
                "{}: {}",
                style.heading(label),
                style.muted("no launcher-owned log has been recorded")
            );
            continue;
        };
        let expected_log = manifest
            .as_ref()
            .and_then(|manifest| current_component_input(profile, manifest, state_key).ok())
            .map(|input| input.log_file);
        if expected_log.as_deref() != Some(path) {
            bail!(
                "refusing to read unauthenticated launcher log path for {label}; render or repair ownership metadata"
            );
        }
        let log_lines = tail_lines(path, execution_id, lines)?;
        print!("{}", render_log_section(style, label, path, &log_lines));
        printed = true;
    }
    if !printed && execution_id.is_some() {
        println!(
            "{}",
            style.warning("no launcher-owned log lines matched the execution id")
        );
    }
    Ok(())
}

fn render_log_section(
    style: crate::terminal::TerminalStyle,
    label: &str,
    path: &Path,
    lines: &[String],
) -> String {
    let mut output = String::new();
    writeln!(
        output,
        "{}",
        style.heading(format!("== {label} ({}) ==", path.display()))
    )
    .unwrap();
    for line in lines {
        writeln!(output, "{line}").unwrap();
    }
    output
}

fn start_profile(profile: &Path) -> Result<()> {
    let stack = read_toml::<StackSource>(&profile.join("stack.toml"))?;
    let providers = read_toml::<ProvidersSource>(&profile.join("providers.toml"))?;
    let live = install::needs_vault(&providers);
    if live {
        // No profile-selected program may run before this check, not even
        // for a version or validation probe.
        install::check_binaries(&stack)?;
        install::generation(profile, &read_active_manifest(profile)?)?;
        provider_vault::was_imported(&profile.join("state/vault")).context(
            "vault_locked: the owner must initialize or repair the provider vault before startup",
        )?;
    }
    prepare_startable_profile(profile, live)?;
    let manifest = read_active_manifest(profile)?;
    let mut state = read_runtime_state(profile)?.unwrap_or_else(|| RuntimeState {
        schema_version: RUNTIME_STATE_SCHEMA_VERSION,
        profile: profile.to_path_buf(),
        generation_id: manifest.generation_id.clone(),
        launch_id: Uuid::new_v4().to_string(),
        processes: BTreeMap::new(),
    });
    refuse_identity_mismatches(&state)?;

    refuse_partial_or_unhealthy_stack(profile, &stack, &state)?;

    let restart_plan = required_restart_plan(profile, &stack, &manifest, &state)?;
    if !restart_plan.is_empty() {
        bail!(
            "managed stack inputs changed for {}; run `hubu stack stop --profile {}` and then `hubu stack start --profile {}`",
            restart_plan.join(", "),
            profile.display(),
            profile.display()
        );
    }
    state.generation_id = manifest.generation_id.clone();
    write_or_remove_runtime_state(profile, &state)?;

    start_missing_components(profile, &stack, &manifest, state, live)
}

fn prepare_startable_profile(profile: &Path, live: bool) -> Result<()> {
    let renderer = env::current_exe().context("locate the running hubu executable")?;
    let initial = doctor::inspect_profile(profile);
    if !initial.is_source_complete() {
        doctor::print_human(profile, &initial);
        bail!("stack source is incomplete or invalid; no process was started");
    }
    if live && !initial.check_passed("active_render_valid") {
        bail!("live startup needs a current protected generation. Review hubu stack render --stage-live and reinstall the reviewed generation.");
    }
    if !live && !initial.is_startable() {
        let outcome = render_profile_with_renderer_outcome(profile, &renderer)?;
        if !outcome.activated {
            bail!(
                "validated generation {} is staged; run `hubu stack stop --profile {}`, `hubu stack activate --generation {} --profile {}`, and then `hubu stack start --profile {}`",
                outcome.generation_id,
                profile.display(),
                outcome.generation_id,
                profile.display(),
                profile.display()
            );
        }
    }
    let preflight = doctor::inspect_profile(profile);
    if !preflight.is_renderable() || !preflight.check_passed("active_render_valid") {
        doctor::print_human(profile, &preflight);
        bail!("stack inputs or credential references are not ready; no process was started");
    }
    Ok(())
}

fn refuse_partial_or_unhealthy_stack(
    profile: &Path,
    stack: &StackSource,
    state: &RuntimeState,
) -> Result<()> {
    let report = doctor::inspect_profile(profile);
    let managed = [
        (
            "hubu-server",
            "hubu",
            stack.hubu.as_ref().and_then(|value| value.ownership),
        ),
        (
            "gongbu-server",
            "gongbu",
            stack.gongbu.as_ref().and_then(|value| value.ownership),
        ),
    ];
    for (key, component, ownership) in &managed {
        if *ownership == Some(Ownership::Managed)
            && !state.processes.contains_key(*key)
            && report.component_ready(component)
        {
            bail!(
                "managed {component} endpoint is served by a compatible process with no launcher ownership metadata; stop that process before running `hubu stack start --profile {}`",
                profile.display()
            );
        }
    }
    if state.processes.is_empty() {
        return Ok(());
    }
    let needs_recovery = managed.iter().any(|(key, component, ownership)| {
        if *ownership != Some(Ownership::Managed) {
            return false;
        }
        match state.processes.get(*key) {
            Some(process) => {
                recorded_process_state(process) != RecordedProcessState::Running
                    || !report.component_ready(component)
            }
            None => !report.component_ready(component),
        }
    });
    if needs_recovery {
        bail!(
            "managed stack is partial or unhealthy; run `hubu stack stop --profile {}` and then `hubu stack start --profile {}`",
            profile.display(),
            profile.display()
        );
    }
    Ok(())
}

fn start_missing_components(
    profile: &Path,
    stack: &StackSource,
    manifest: &ActiveManifest,
    mut state: RuntimeState,
    live: bool,
) -> Result<()> {
    validate_start_prerequisites(profile, stack)?;
    let generation = if live {
        install::check_binaries(stack)?;
        install::generation(profile, manifest)?
    } else {
        active_generation_path(&profile.join("generated"), manifest)?
    };
    prepare_managed_credential_storage(profile, manifest, &generation)?;
    stack_bootstrap::disable_core_dumps()?;
    let (hubu, mut gongbu) = stack_bootstrap::generate()?;
    // Decide once. Never fill a missing partner with material from another run.
    let starting = state.processes.is_empty();
    if starting && live {
        match provider_vault::unlock_method(&profile.join("state/vault"))? {
            provider_vault::UnlockMethod::TouchId => {
                eprintln!("Gongbu will request Touch ID for hubu stack start.");
            }
            provider_vault::UnlockMethod::Passphrase => {
                gongbu.passphrase = Some(provider_key::prompt(
                    "hubu stack start — vault passphrase: ",
                )?);
            }
        }
    }
    let mut started = Vec::<StartedProcess>::new();
    let mut preserve_started_on_error = false;
    let result = (|| {
        if stack.hubu.as_ref().and_then(|value| value.ownership) == Some(Ownership::Managed)
            && starting
        {
            refuse_duplicate_owned_spawn(&state, "hubu-server")?;
            let process = spawn_component(
                profile,
                manifest,
                &generation,
                live,
                "hubu-server",
                |pipe| hubu.write(pipe),
            )?;
            drop(hubu);
            state
                .processes
                .insert("hubu-server".into(), process.record.clone());
            started.push(process);
            write_runtime_state(profile, &state)?;
            let timeout = Duration::from_millis(stack.runtime.hubu_startup_timeout_ms);
            wait_for_component(
                profile,
                "hubu",
                live,
                started.last_mut().expect("started"),
                timeout,
            )?;
            refresh_started_identity(&mut state, started.last_mut().expect("started"), profile)?;
        }

        if stack.gongbu.as_ref().and_then(|value| value.ownership) == Some(Ownership::Managed)
            && starting
        {
            refuse_duplicate_owned_spawn(&state, "gongbu-server")?;
            if !doctor::inspect_profile(profile).component_ready("hubu") {
                bail!("Hubu did not pass its dependency gate before Gongbu startup");
            }
            bootstrap_managed_gongbu_credentials(profile, manifest, &generation)?;
            let process = spawn_component(
                profile,
                manifest,
                &generation,
                live,
                "gongbu-server",
                |pipe| gongbu.write(pipe),
            )?;
            drop(gongbu);
            state
                .processes
                .insert("gongbu-server".into(), process.record.clone());
            started.push(process);
            write_runtime_state(profile, &state)?;
            let timeout = Duration::from_millis(
                stack.runtime.temporal_startup_timeout_ms + stack.runtime.hubu_startup_timeout_ms,
            );
            wait_for_component(
                profile,
                "gongbu",
                live,
                started.last_mut().expect("started"),
                timeout,
            )?;
            refresh_started_identity(&mut state, started.last_mut().expect("started"), profile)?;
        }

        let final_report = doctor::inspect_profile(profile);
        if !final_report.is_running_ready() {
            doctor::print_human(profile, &final_report);
            if has_managed_components(stack) && managed_components_ready(stack, &final_report) {
                preserve_started_on_error = true;
                bail!(
                    "managed stack prerequisites are running, but an external component is unavailable; restore the external component, then rerun `hubu stack start --profile {}`",
                    profile.display()
                );
            }
            bail!("stack did not reach running_ready");
        }
        Ok(())
    })();

    if let Err(error) = result {
        if !preserve_started_on_error {
            rollback_started_processes(profile, &mut state, &mut started);
        }
        return Err(error);
    }
    drop(started);
    let handoff = codex_handoff(profile, &crate::hubu_home())?;
    let codex_path = crate::default_codex_config_path();
    if crate::codex_mcp::profile_config_is_stale(&codex_path, &handoff)? {
        println!("The managed Codex config needs a per-agent credential. Run `hubu init codex --stack-profile {}` and restart Codex.", profile.display());
    }
    let style = crate::terminal::stdout();
    println!(
        "{}: {}",
        style.success("stack running_ready"),
        style.accent(profile.display())
    );
    println!(
        "{}: {}",
        style.label("next"),
        style.command(format!(
            "hubu init codex --stack-profile {}",
            profile.display()
        ))
    );
    Ok(())
}

fn prepare_managed_credential_storage(
    profile: &Path,
    manifest: &ActiveManifest,
    generation: &Path,
) -> Result<()> {
    ensure_managed_credential_ignore(profile)?;
    let (paths, _) = credential_paths_in_generation(profile, manifest, generation)?;
    let mut directories = Vec::new();
    if manifest
        .generated_file_digests
        .contains_key("hubu-launch.json")
    {
        if let Some(parent) = paths.hubu_auth.parent() {
            directories.push(parent.to_path_buf());
        }
    }
    if paths.managed_gongbu_handoff {
        directories.push(paths.gongbu_secret_dir);
    }
    directories.sort();
    directories.dedup();
    for directory in directories {
        create_secure_dir(&directory)?;
        let metadata = fs::symlink_metadata(&directory)
            .with_context(|| "inspect managed credential directory")?;
        if !metadata.file_type().is_dir() {
            bail!("managed credential directory is unsafe");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                bail!("managed credential directory must exclude group and other access");
            }
        }
    }
    Ok(())
}

fn bootstrap_managed_gongbu_credentials(
    profile: &Path,
    manifest: &ActiveManifest,
    generation: &Path,
) -> Result<()> {
    let (paths, startup_timeout_ms) =
        credential_paths_in_generation(profile, manifest, generation)?;
    if !paths.managed_gongbu_handoff {
        return Ok(());
    }
    verify_generated_file(generation, manifest, "gongbu-server.json")?;
    let binary = manifest
        .binary_provenance
        .iter()
        .find(|value| value.component == "gongbu-server")
        .map(|value| value.path.clone())
        .ok_or_else(|| anyhow!("active manifest has no managed Gongbu binary"))?;
    let mut child = Command::new(&binary)
        .args(["credentials", "bootstrap-managed", "--config"])
        .arg(generation.join("gongbu-server.json"))
        .arg("--caller-token-file")
        .arg(
            paths
                .gongbu_caller
                .as_ref()
                .expect("managed Gongbu caller path"),
        )
        .arg("--secret-dir")
        .arg(&paths.gongbu_secret_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| "start managed Gongbu credential handoff")?;
    let deadline = Instant::now() + Duration::from_millis(startup_timeout_ms);
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            bail!("managed Gongbu credential handoff failed without starting Gongbu");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("managed Gongbu credential handoff timed out without starting Gongbu");
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
}

fn validate_start_prerequisites(profile: &Path, stack: &StackSource) -> Result<()> {
    let report = doctor::inspect_profile(profile);
    let gongbu_managed =
        stack.gongbu.as_ref().and_then(|value| value.ownership) == Some(Ownership::Managed);
    if !gongbu_managed {
        return Ok(());
    }
    if stack.hubu.as_ref().and_then(|value| value.ownership) != Some(Ownership::Managed) {
        bail!("the managed executor requires managed Hubu for per-start credentials. Start the pair together");
    }
    if stack.temporal.as_ref().and_then(|value| value.mode) == Some(TemporalMode::External)
        && !report.check_passed("temporal_reachable")
    {
        bail!("external Temporal dependency is not reachable; no managed process was started");
    }
    Ok(())
}

fn managed_components_ready(stack: &StackSource, report: &doctor::DoctorReport) -> bool {
    [
        (
            "hubu",
            stack.hubu.as_ref().and_then(|value| value.ownership),
        ),
        (
            "gongbu",
            stack.gongbu.as_ref().and_then(|value| value.ownership),
        ),
    ]
    .into_iter()
    .all(|(component, ownership)| {
        ownership != Some(Ownership::Managed) || report.component_ready(component)
    })
}

fn has_managed_components(stack: &StackSource) -> bool {
    stack.hubu.as_ref().and_then(|value| value.ownership) == Some(Ownership::Managed)
        || stack.gongbu.as_ref().and_then(|value| value.ownership) == Some(Ownership::Managed)
}

fn refuse_duplicate_owned_spawn(state: &RuntimeState, component: &str) -> Result<()> {
    if let Some(process) = state.processes.get(component) {
        bail!(
            "refusing to start a duplicate {component}: launcher-owned PID {} is alive but not ready; run stack stop, then stack start, after inspecting status and logs",
            process.pid
        );
    }
    Ok(())
}

fn stop_profile(profile: &Path, selection: ComponentSelection, forget_stale: bool) -> Result<()> {
    stop_components(profile, selection, forget_stale)
}

fn stop_components(
    profile: &Path,
    selection: ComponentSelection,
    forget_stale: bool,
) -> Result<()> {
    let Some(mut state) = read_runtime_state(profile)? else {
        println!(
            "{}: {}",
            crate::terminal::stdout().muted("stack stop unchanged"),
            crate::terminal::stdout().muted("no launcher-owned processes")
        );
        return Ok(());
    };
    let worker_drain_timeout_ms = read_toml::<StackSource>(&profile.join("stack.toml"))
        .map(|stack| stack.runtime.worker_drain_timeout_ms)
        .unwrap_or_else(|_| RuntimePolicy::default().worker_drain_timeout_ms);
    let selected = selected_components(selection);
    let order = ["gongbu-server", "hubu-server"];
    let mut stale = Vec::new();
    for key in order {
        if !selected.contains(key) {
            continue;
        }
        let Some(process) = state.processes.get(key).cloned() else {
            continue;
        };
        match recorded_process_state(&process) {
            RecordedProcessState::Exited => {
                state.processes.remove(key);
            }
            RecordedProcessState::IdentityMismatch if forget_stale => {
                let style = crate::terminal::stdout();
                println!(
                    "{} {} ownership metadata without signalling PID {}",
                    style.warning("forgot stale"),
                    style.accent(key),
                    style.accent(process.pid)
                );
                state.processes.remove(key);
            }
            RecordedProcessState::IdentityMismatch => {
                stale.push(format!("{key} PID {}", process.pid))
            }
            RecordedProcessState::Running => {
                let grace = if key == "gongbu-server" {
                    Duration::from_millis(worker_drain_timeout_ms).saturating_add(STOP_GRACE_FLOOR)
                } else {
                    STOP_GRACE_FLOOR
                };
                stop_owned_process(&process, grace)?;
                state.processes.remove(key);
                let style = crate::terminal::stdout();
                println!(
                    "{} {} PID {}",
                    style.success("stopped"),
                    style.accent(key),
                    style.accent(process.pid)
                );
            }
        }
        write_or_remove_runtime_state(profile, &state)?;
    }
    if !stale.is_empty() {
        bail!(
            "stale ownership metadata was not signalled: {}; inspect stack status, then use --forget-stale only after confirming ownership is gone",
            stale.join(", ")
        );
    }
    write_or_remove_runtime_state(profile, &state)?;
    Ok(())
}

struct StartedProcess {
    record: OwnedProcess,
    child: Child,
}

fn spawn_component(
    profile: &Path,
    manifest: &ActiveManifest,
    generation: &Path,
    live: bool,
    component: &str,
    bootstrap: impl FnOnce(std::process::ChildStdin) -> std::io::Result<()>,
) -> Result<StartedProcess> {
    let (config_name, default_log_name) = match component {
        "hubu-server" => ("hubu-launch.json", "hubu-server.log"),
        "gongbu-server" => ("gongbu-server.json", "gongbu-server.log"),
        _ => bail!("unsupported managed component `{component}`"),
    };
    let binary = manifest
        .binary_provenance
        .iter()
        .find(|value| value.component == component)
        .map(|value| value.path.clone())
        .ok_or_else(|| anyhow!("active manifest has no `{component}` binary provenance"))?;
    let config = generation.join(config_name);
    verify_generated_file(generation, manifest, config_name)?;
    let config_digest = manifest
        .generated_file_digests
        .get(config_name)
        .cloned()
        .ok_or_else(|| anyhow!("active manifest has no `{config_name}` digest"))?;
    let log_file = manifest
        .process_log_files
        .get(component)
        .and_then(Clone::clone)
        .unwrap_or_else(|| runtime_dir(profile).join("logs").join(default_log_name));
    if let Some(parent) = log_file.parent() {
        create_secure_dir(parent)?;
    }
    let mut command = Command::new(&binary);
    if live {
        // Do not pass provider variables, proxies or library overrides to
        // either member of the trusted pair.
        command.env_clear().env("PATH", "/usr/bin:/bin");
        for name in ["HOME", "TMPDIR", "LANG"] {
            if let Some(value) = env::var_os(name) {
                command.env(name, value);
            }
        }
    }
    command
        .args(["serve", "--config"])
        .arg(&config)
        .stdin(Stdio::piped());
    if component == "gongbu-server" {
        let (paths, _) = credential_paths_in_generation(profile, manifest, generation)?;
        if paths.managed_gongbu_handoff {
            command.env("GONGBU_MANAGED_CREDENTIAL_DIR", paths.gongbu_secret_dir);
        } else {
            command.env_remove("GONGBU_MANAGED_CREDENTIAL_DIR");
        }
    }
    if component == "hubu-server" {
        let stderr_log_file = hubu_stderr_log_file(profile);
        if let Some(parent) = stderr_log_file.parent() {
            create_secure_dir(parent)?;
        }
        // Ensure `stack logs` has a securely validated structured-log target
        // even before Hubu emits its first event. Drop the descriptor before
        // spawn so Hubu remains the only process holding and rotating the file.
        drop(open_append_secure(&log_file)?);
        command
            .stdout(Stdio::null())
            .stderr(Stdio::from(open_truncate_secure(&stderr_log_file)?));
    } else {
        let log = open_append_secure(&log_file)?;
        let stderr = log.try_clone()?;
        command.stdout(Stdio::from(log)).stderr(Stdio::from(stderr));
    }
    for name in [
        "HUBU_AUTH_TOKEN",
        "HUBU_AUTH_TOKEN_FILE",
        "HUBU_AGENT_TOKEN",
        "HUBU_AGENT_TOKEN_FILE",
        "HUBU_APPROVAL_TOKEN",
        "HUBU_RECONCILIATION_TOKEN",
        "HUBU_DB_PATH",
        "HUBU_LOG_FILE",
        "HUBU_LOG_STDERR",
    ] {
        command.env_remove(name);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("start `{component}` from `{}`", binary.display()))?;
    if let Err(error) = bootstrap(child.stdin.take().expect("piped bootstrap stdin")) {
        let _ = terminate_child_group(&mut child);
        return Err(error)
            .context("bootstrap_invalid: report to the owner and restart the stack together");
    }
    let identity_deadline = Instant::now() + Duration::from_secs(2);
    let identity = loop {
        if let Some(identity) = process_identity(child.id()) {
            break identity;
        }
        if let Some(status) = child.try_wait()? {
            bail!("{component} exited before ownership identity was recorded: {status}");
        }
        if Instant::now() >= identity_deadline {
            let _ = terminate_child_group(&mut child);
            bail!("could not record a stable process identity for {component}");
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    };
    Ok(StartedProcess {
        record: OwnedProcess {
            component: component.into(),
            pid: child.id(),
            process_identity: identity,
            binary,
            config,
            config_digest,
            generation_id: manifest.generation_id.clone(),
            log_file,
            started_at: chrono::Utc::now().to_rfc3339(),
        },
        child,
    })
}

fn wait_for_component(
    profile: &Path,
    component: &str,
    live: bool,
    process: &mut StartedProcess,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if doctor::inspect_profile(profile).component_ready(component) {
            return Ok(());
        }
        if let Some(status) = process.child.try_wait()? {
            if component == "gongbu" && live {
                bail!("Gongbu exited before readiness with {status}. Check its log for vault_locked or provider_key_missing. Report to the owner and restart together.");
            }
            bail!("{component} exited before readiness with {status}");
        }
        if Instant::now() >= deadline {
            bail!(
                "{component} readiness timed out after {} ms",
                timeout.as_millis()
            );
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
}

fn refresh_started_identity(
    state: &mut RuntimeState,
    process: &mut StartedProcess,
    profile: &Path,
) -> Result<()> {
    let identity = process_identity(process.record.pid)
        .ok_or_else(|| anyhow!("managed process exited while finalizing ownership metadata"))?;
    process.record.process_identity = identity;
    state
        .processes
        .insert(process.record.component.clone(), process.record.clone());
    write_runtime_state(profile, state)
}

fn rollback_started_processes(
    profile: &Path,
    state: &mut RuntimeState,
    started: &mut [StartedProcess],
) {
    for process in started.iter_mut().rev() {
        let _ = terminate_child_group(&mut process.child);
        state.processes.remove(&process.record.component);
    }
    let _ = write_or_remove_runtime_state(profile, state);
}

fn terminate_child_group(child: &mut Child) -> Result<()> {
    signal_process_group(child.id(), "TERM")?;
    let deadline = Instant::now() + STOP_GRACE_FLOOR;
    while Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    signal_process_group(child.id(), "KILL")?;
    let _ = child.wait();
    Ok(())
}

fn stop_owned_process(process: &OwnedProcess, grace: Duration) -> Result<()> {
    if recorded_process_state(process) != RecordedProcessState::Running {
        bail!(
            "refusing to signal {} because its process identity changed",
            process.component
        );
    }
    signal_process(process.pid, "TERM")?;
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if recorded_process_state(process) != RecordedProcessState::Running {
            return Ok(());
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    if recorded_process_state(process) == RecordedProcessState::Running {
        signal_process_group(process.pid, "KILL")?;
    }
    let hard_deadline = Instant::now() + STOP_GRACE_FLOOR;
    while Instant::now() < hard_deadline {
        if recorded_process_state(process) != RecordedProcessState::Running {
            return Ok(());
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    bail!(
        "{} did not exit after graceful and hard termination",
        process.component
    )
}

fn signal_process(pid: u32, signal: &str) -> Result<()> {
    let status = Command::new("/bin/kill")
        .args([format!("-{signal}"), pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        bail!("failed to send SIG{signal} to PID {pid}");
    }
    Ok(())
}

fn signal_process_group(pid: u32, signal: &str) -> Result<()> {
    let status = Command::new("/bin/kill")
        .args([format!("-{signal}"), "--".into(), format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        bail!("failed to send SIG{signal} to process group {pid}");
    }
    Ok(())
}

fn open_append_secure(path: &Path) -> Result<File> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!(
            "refusing to use symlinked launcher log `{}`",
            path.display()
        );
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .with_context(|| format!("open launcher log `{}`", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn open_truncate_secure(path: &Path) -> Result<File> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!(
            "refusing to use symlinked launcher stderr log `{}`",
            path.display()
        );
    }
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .with_context(|| format!("open launcher stderr log `{}`", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn hubu_stderr_log_file(profile: &Path) -> PathBuf {
    runtime_dir(profile).join("logs").join(HUBU_STDERR_LOG)
}

fn refuse_identity_mismatches(state: &RuntimeState) -> Result<()> {
    let stale = state
        .processes
        .values()
        .filter(|process| recorded_process_state(process) == RecordedProcessState::IdentityMismatch)
        .map(|process| format!("{} PID {}", process.component, process.pid))
        .collect::<Vec<_>>();
    if stale.is_empty() {
        Ok(())
    } else {
        bail!(
            "stale launcher ownership metadata detected for {}; no PID was signalled; inspect status and use stack stop --forget-stale after confirming ownership",
            stale.join(", ")
        )
    }
}

fn required_restart_plan(
    profile: &Path,
    stack: &StackSource,
    manifest: &ActiveManifest,
    state: &RuntimeState,
) -> Result<Vec<String>> {
    let mut keys = BTreeSet::new();
    for key in ["hubu-server", "gongbu-server"] {
        let Some(process) = state.processes.get(key) else {
            continue;
        };
        let ownership = if key == "hubu-server" {
            stack.hubu.as_ref().and_then(|value| value.ownership)
        } else {
            stack.gongbu.as_ref().and_then(|value| value.ownership)
        };
        if ownership != Some(Ownership::Managed) {
            keys.insert(key.to_owned());
            continue;
        }
        let current = current_component_input(profile, manifest, key)?;
        if process.binary != current.binary
            || process.config_digest != current.config_digest
            || process.log_file != current.log_file
        {
            keys.insert(key.to_owned());
        }
    }
    if keys.contains("hubu-server") && state.processes.contains_key("gongbu-server") {
        keys.insert("gongbu-server".into());
    }
    if keys.contains("gongbu-server") && state.processes.contains_key("hubu-server") {
        keys.insert("hubu-server".into());
    }
    let order = ["gongbu-server", "hubu-server"];
    Ok(order
        .into_iter()
        .filter(|key| keys.contains(*key))
        .map(str::to_owned)
        .collect())
}

struct ComponentInput {
    binary: PathBuf,
    config_digest: String,
    log_file: PathBuf,
}

fn current_component_input(
    profile: &Path,
    manifest: &ActiveManifest,
    component: &str,
) -> Result<ComponentInput> {
    let (config_name, default_log_name) = match component {
        "hubu-server" => ("hubu-launch.json", "hubu-server.log"),
        "gongbu-server" => ("gongbu-server.json", "gongbu-server.log"),
        _ => bail!("unknown managed component `{component}`"),
    };
    let binary = manifest
        .binary_provenance
        .iter()
        .find(|value| value.component == component)
        .map(|value| value.path.clone())
        .ok_or_else(|| anyhow!("active manifest has no `{component}` binary"))?;
    let config_digest = manifest
        .generated_file_digests
        .get(config_name)
        .cloned()
        .ok_or_else(|| anyhow!("active manifest has no `{config_name}` digest"))?;
    let log_file = manifest
        .process_log_files
        .get(component)
        .and_then(Clone::clone)
        .unwrap_or_else(|| runtime_dir(profile).join("logs").join(default_log_name));
    Ok(ComponentInput {
        binary,
        config_digest,
        log_file,
    })
}

fn source_digests(profile: &Path) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for name in ["credentials.toml", "providers.toml", "stack.toml"] {
        values.insert(name.to_owned(), digest(&fs::read(profile.join(name))?));
    }
    Ok(values)
}

fn write_or_remove_runtime_state(profile: &Path, state: &RuntimeState) -> Result<()> {
    if state.processes.is_empty() {
        remove_runtime_state(profile)
    } else {
        write_runtime_state(profile, state)
    }
}

fn tail_lines(path: &Path, filter: Option<&str>, limit: usize) -> Result<Vec<String>> {
    let mut file = File::open(path).with_context(|| format!("open log `{}`", path.display()))?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(MAX_LOG_READ_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(MAX_LOG_READ_BYTES).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut selected = text
        .lines()
        .filter(|line| filter.is_none_or(|needle| line.contains(needle)))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if selected.len() > limit {
        selected.drain(..selected.len() - limit);
    }
    Ok(selected)
}

fn runtime_dir(profile: &Path) -> PathBuf {
    profile.join("runtime")
}

#[derive(Debug)]
pub(super) struct LifecycleLock {
    _file: File,
}

pub(super) fn acquire_lifecycle_lock(profile: &Path) -> Result<LifecycleLock> {
    if !profile.is_dir() {
        bail!(
            "stack profile `{}` does not exist; run stack init first",
            profile.display()
        );
    }
    create_secure_dir(&runtime_dir(profile))?;
    let path = runtime_dir(profile).join("lifecycle.lock");
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = options
            .open(&path)
            .with_context(|| format!("open lifecycle lock `{}`", path.display()))?;
        // SAFETY: flock only observes this live file descriptor; LifecycleLock owns the
        // File for the full mutation and Drop closes it, releasing the kernel lock.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                bail!(
                    "another lifecycle command is already operating on profile `{}`",
                    profile.display()
                );
            }
            return Err(error).with_context(|| format!("lock `{}`", path.display()));
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(LifecycleLock { _file: file })
    }
    #[cfg(not(unix))]
    {
        let _ = options;
        bail!("stack lifecycle locking is not supported on this platform")
    }
}

pub(super) fn ensure_profile_stopped(profile: &Path) -> Result<()> {
    if runtime_state_path(profile).exists() {
        bail!(
            "launcher-owned managed components must be stopped before activation; run `hubu stack stop --profile {}`",
            profile.display()
        );
    }
    let stack = read_toml::<StackSource>(&profile.join("stack.toml"))?;
    let mut endpoints = Vec::new();
    for (component, ownership, endpoint) in [
        (
            "hubu-server",
            stack.hubu.as_ref().and_then(|value| value.ownership),
            stack
                .hubu
                .as_ref()
                .and_then(|value| value.endpoint.as_deref()),
        ),
        (
            "gongbu-server",
            stack.gongbu.as_ref().and_then(|value| value.ownership),
            stack
                .gongbu
                .as_ref()
                .and_then(|value| value.endpoint.as_deref()),
        ),
    ] {
        if ownership == Some(Ownership::Managed) {
            if let Some(endpoint) = endpoint {
                endpoints.push((component, "current source", endpoint.to_string()));
            }
        }
    }
    let generated = profile.join("generated");
    let active_path = generated.join("active-manifest.json");
    if active_path.exists() {
        let active: ActiveManifest =
            read_json(&active_path).context("read active generation before activation")?;
        validate_manifest_integrity(&generated, &active)
            .context("validate active generation before activation")?;
        let generation = active_generation_path(&generated, &active)?;
        let handoff: CodexHandoff = read_json(&generation.join("client-handoff.json"))?;
        if handoff.schema_version != 2 {
            bail!("active client handoff has an unsupported schema_version; run `hubu stack render`, activate the schema-v2 generation, and reinitialize the client");
        }
        if active
            .generated_file_digests
            .contains_key("hubu-launch.json")
        {
            endpoints.push(("hubu-server", "active generation", handoff.hubu_endpoint));
        }
        if active
            .generated_file_digests
            .contains_key("gongbu-server.json")
        {
            endpoints.push((
                "gongbu-server",
                "active generation",
                handoff
                    .gongbu_endpoint
                    .ok_or_else(|| anyhow!("active managed Gongbu handoff has no endpoint"))?,
            ));
        }
    }
    let mut checked = BTreeSet::new();
    let mut reachable = Vec::new();
    for (component, source, endpoint) in endpoints {
        if checked.insert((component, endpoint.clone()))
            && managed_endpoint_accepts_connections(&endpoint)
        {
            reachable.push(format!("{component} ({source}: {endpoint})"));
        }
    }
    if !reachable.is_empty() {
        bail!(
            "managed endpoints still accept connections for {}; this profile has no ownership metadata and will not signal them, so stop those processes through their owner before activating",
            reachable.join(", ")
        );
    }
    Ok(())
}

fn managed_endpoint_accepts_connections(endpoint: &str) -> bool {
    if let Some(address) = stack_bootstrap::executor_socket(endpoint) {
        return TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok();
    }
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    (host, port)
        .to_socket_addrs()
        .ok()
        .into_iter()
        .flatten()
        .any(|address| TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok())
}

fn runtime_state_path(profile: &Path) -> PathBuf {
    runtime_dir(profile).join(STATE_FILE)
}

fn read_runtime_state(profile: &Path) -> Result<Option<RuntimeState>> {
    let path = runtime_state_path(profile);
    if !path.exists() {
        return Ok(None);
    }
    let state: RuntimeState = read_json(&path)
        .with_context(|| format!("read launcher ownership metadata `{}`", path.display()))?;
    if state.schema_version != RUNTIME_STATE_SCHEMA_VERSION || state.profile != profile {
        bail!("launcher ownership metadata is incompatible with this profile");
    }
    let mut pids = BTreeSet::new();
    for (key, process) in &state.processes {
        if !matches!(key.as_str(), "hubu-server" | "gongbu-server")
            || process.component != *key
            || process.pid == 0
            || !pids.insert(process.pid)
            || !process.binary.is_absolute()
            || !process.config.is_absolute()
            || !process.log_file.is_absolute()
        {
            bail!("launcher ownership metadata contains an invalid process record");
        }
    }
    Ok(Some(state))
}

fn write_runtime_state(profile: &Path, state: &RuntimeState) -> Result<()> {
    create_secure_dir(&runtime_dir(profile))?;
    let path = runtime_state_path(profile);
    let temp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4()));
    write_json_secure(&temp, &serde_json::to_value(state)?)?;
    if let Err(error) = fs::rename(&temp, &path) {
        let _ = fs::remove_file(&temp);
        return Err(error).with_context(|| format!("activate `{}`", path.display()));
    }
    Ok(())
}

fn remove_runtime_state(profile: &Path) -> Result<()> {
    let path = runtime_state_path(profile);
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("remove `{}`", path.display()))?;
    }
    Ok(())
}

fn recorded_process_state(process: &OwnedProcess) -> RecordedProcessState {
    match process_identity(process.pid) {
        None => RecordedProcessState::Exited,
        Some(identity) if identity == process.process_identity => RecordedProcessState::Running,
        Some(_) => RecordedProcessState::IdentityMismatch,
    }
}

fn process_identity(pid: u32) -> Option<String> {
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart=", "-o", "command="])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.len() > 32 * 1024 {
        return None;
    }
    let identity = String::from_utf8(output.stdout).ok()?;
    let normalized = identity.split_whitespace().collect::<Vec<_>>().join(" ");
    (!normalized.is_empty()).then_some(normalized)
}

fn read_active_manifest(profile: &Path) -> Result<ActiveManifest> {
    let manifest: ActiveManifest = read_json(&profile.join("generated/active-manifest.json"))?;
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        bail!("active manifest has an unsupported schema version");
    }
    active_generation_path(&profile.join("generated"), &manifest)?;
    Ok(manifest)
}

fn read_toml<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let text = fs::read_to_string(path).with_context(|| format!("read `{}`", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parse `{}`", path.display()))
}

fn take_flag(args: &mut Vec<String>, name: &str) -> bool {
    if let Some(index) = args.iter().position(|arg| arg == name) {
        args.remove(index);
        true
    } else {
        false
    }
}

fn take_value(args: &mut Vec<String>, name: &str) -> Result<Option<String>> {
    let Some(index) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    args.remove(index);
    if index >= args.len() || args[index].starts_with('-') {
        bail!("missing value for {name}");
    }
    Ok(Some(args.remove(index)))
}

fn parse_component(value: &str) -> Result<ComponentSelection> {
    match value {
        "hubu" | "hubu-server" => Ok(ComponentSelection::Hubu),
        "gongbu" | "gongbu-server" => Ok(ComponentSelection::Gongbu),
        "all" => Ok(ComponentSelection::All),
        _ => bail!("--component must be hubu, gongbu, or all"),
    }
}

fn selected_components(selection: ComponentSelection) -> BTreeSet<&'static str> {
    match selection {
        ComponentSelection::Hubu => BTreeSet::from(["hubu-server"]),
        ComponentSelection::Gongbu => BTreeSet::from(["gongbu-server"]),
        ComponentSelection::All => BTreeSet::from(["hubu-server", "gongbu-server"]),
    }
}

fn classification_name(value: doctor::ProfileClassification) -> &'static str {
    match value {
        doctor::ProfileClassification::Invalid => "invalid",
        doctor::ProfileClassification::Incomplete => "incomplete",
        doctor::ProfileClassification::ReadyToRender => "ready_to_render",
        doctor::ProfileClassification::ReadyToStart => "ready_to_start",
        doctor::ProfileClassification::RunningReady => "running_ready",
    }
}

fn temporal_workflow_command(
    temporal: Option<&TemporalSource>,
    gongbu_ownership: Option<Ownership>,
) -> String {
    if gongbu_ownership == Some(Ownership::External) {
        return "consult the external Gongbu operator for its Temporal workflow endpoint".into();
    }
    let namespace = temporal
        .and_then(|value| value.namespace.as_deref())
        .unwrap_or("default");
    match temporal.and_then(|value| value.mode) {
        Some(TemporalMode::ManagedLocal) => format!(
            "temporal workflow list --address 127.0.0.1:{} --namespace {}",
            temporal.and_then(|value| value.rpc_port).unwrap_or(7233),
            shell_word(namespace)
        ),
        Some(TemporalMode::External) => format!(
            "temporal workflow list --address <configured-external-address> --namespace {}",
            shell_word(namespace)
        ),
        None => "complete stack.toml:temporal before listing workflows".into(),
    }
}

fn shell_display(path: &Path) -> String {
    shell_word(&path.display().to_string())
}

fn shell_word(value: &str) -> String {
    if value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"/_-.".contains(&byte))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn print_start_help() {
    println!(
        "Start a fully stopped local stack or report an already healthy stack\n\nUsage:\n  hubu stack start [--profile ABSOLUTE_DIR]\n\nA partial, unhealthy, or changed managed stack must be stopped gracefully before it can be started again"
    );
}

fn print_status_help() {
    println!(
        "Show component-aware local stack state without changing it\n\nUsage:\n  hubu stack status [--profile ABSOLUTE_DIR] [--json]"
    );
}

fn print_logs_help() {
    println!(
        "Read launcher-owned managed component logs\n\nUsage:\n  hubu stack logs [--profile ABSOLUTE_DIR] [--component hubu|gongbu|all] [--execution-id ID] [--lines N]"
    );
}

fn print_stop_help() {
    println!(
        "Stop launcher-owned components in reverse dependency order\n\nUsage:\n  hubu stack stop [--profile ABSOLUTE_DIR] [--forget-stale]\n\n--forget-stale removes stale ownership metadata only after refusing to signal the mismatched PID"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tempfile::tempdir;

    fn strip_ansi(value: &str) -> String {
        let mut output = String::new();
        let mut chars = value.chars().peekable();
        while let Some(character) = chars.next() {
            if character == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
                for code in chars.by_ref() {
                    if code == 'm' {
                        break;
                    }
                }
            } else {
                output.push(character);
            }
        }
        output
    }

    fn presentation_status() -> StackStatusReport {
        StackStatusReport {
            schema_version: STATUS_SCHEMA_VERSION,
            profile: PathBuf::from("/profiles/demo"),
            classification: "running_ready".into(),
            mode: Some("live"),
            executor: Some("gongbu"),
            generation_id: Some("a".repeat(64)),
            source_or_render_drift: true,
            restart_impact: vec!["gongbu-server".into()],
            components: vec![
                ComponentStatus {
                    component: "hubu",
                    ownership: "managed",
                    lifecycle: "owned_running",
                    ready: true,
                    pid: Some(4242),
                    log_file: Some(PathBuf::from("/profiles/demo/hubu.log")),
                    guidance: "this profile may stop the recorded process".into(),
                },
                ComponentStatus {
                    component: "gongbu",
                    ownership: "managed",
                    lifecycle: "owned_unhealthy",
                    ready: false,
                    pid: Some(4343),
                    log_file: Some(PathBuf::from("/profiles/demo/gongbu.log")),
                    guidance: "run stack stop, then stack start".into(),
                },
            ],
            temporal: TemporalStatus {
                ownership: "gongbu_managed_local",
                ui_url: Some("http://127.0.0.1:8233".into()),
                namespace: Some("default".into()),
                task_queue: Some("gongbu".into()),
                worker_ready: false,
            },
            unified_mcp: UnifiedMcpStatus {
                lifecycle: "client_owned",
                compatible: true,
                guidance: "hubu init codex --stack-profile /profiles/demo".into(),
            },
            commands: BTreeMap::from([
                (
                    "doctor".into(),
                    "hubu stack doctor --profile /profiles/demo".into(),
                ),
                (
                    "start".into(),
                    "hubu stack start --profile /profiles/demo".into(),
                ),
            ]),
        }
    }

    #[test]
    fn status_plain_output_has_readable_sections() {
        let output = render_status(
            crate::terminal::TerminalStyle::plain(),
            &presentation_status(),
        );

        assert!(!output.contains('\u{1b}'));
        assert!(output.starts_with("Hubu stack status\n\nSummary\n"));
        for heading in [
            "Components",
            "Temporal",
            "Unified MCP",
            "Suggested commands",
        ] {
            assert!(output.contains(&format!("\n{heading}\n")));
        }
        assert!(output.contains("Lifecycle         owned_running"));
        assert!(output.contains("Lifecycle         owned_unhealthy"));
        assert!(output.contains("Source/render drift   yes"));
        assert!(output.contains("doctor  hubu stack doctor --profile /profiles/demo"));
    }

    #[test]
    fn status_ansi_output_preserves_plain_text() {
        let report = presentation_status();
        let plain = render_status(crate::terminal::TerminalStyle::plain(), &report);
        let colored = render_status(crate::terminal::TerminalStyle::colored(), &report);

        assert!(colored.contains("\u{1b}["));
        assert!(colored.matches("\u{1b}[").count() >= 20);
        assert_eq!(strip_ansi(&colored), plain);
    }

    #[test]
    fn stopped_readiness_is_neutral_while_unhealthy_readiness_is_an_error() {
        let style = crate::terminal::TerminalStyle::colored();

        assert_eq!(
            readiness_display(style, false, "stopped"),
            style.muted("no")
        );
        assert_eq!(
            readiness_display(style, false, "owned_unhealthy"),
            style.error("no")
        );
        assert_eq!(
            compatibility_display(style, false, false),
            style.muted("no")
        );
        assert_eq!(compatibility_display(style, false, true), style.error("no"));
    }

    #[test]
    fn log_section_styles_only_hubu_owned_header() {
        let payload = r#"{"status":"failed","message":"red must stay data"}"#.to_string();
        let colored = render_log_section(
            crate::terminal::TerminalStyle::colored(),
            "hubu",
            Path::new("/profiles/demo/hubu.log"),
            std::slice::from_ref(&payload),
        );

        assert!(colored.lines().next().unwrap().contains("\u{1b}["));
        assert_eq!(colored.lines().nth(1), Some(payload.as_str()));
        assert_eq!(
            strip_ansi(&colored),
            render_log_section(
                crate::terminal::TerminalStyle::plain(),
                "hubu",
                Path::new("/profiles/demo/hubu.log"),
                &[payload]
            )
        );
    }

    fn process(component: &str, pid: u32, identity: String) -> OwnedProcess {
        OwnedProcess {
            component: component.into(),
            pid,
            process_identity: identity,
            binary: PathBuf::from(format!("/tmp/{component}")),
            config: PathBuf::from(format!("/tmp/{component}.json")),
            config_digest: "sha256:old".into(),
            generation_id: "generation-old".into(),
            log_file: PathBuf::from(format!("/tmp/{component}.log")),
            started_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn manifest(root: &Path) -> ActiveManifest {
        ActiveManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            generation_id: "a".repeat(64),
            generation: format!("generations/{}", "a".repeat(64)),
            source_schema_versions: BTreeMap::new(),
            source_digests: BTreeMap::new(),
            generated_file_digests: BTreeMap::from([
                ("hubu-launch.json".into(), "sha256:new-hubu".into()),
                ("gongbu-server.json".into(), "sha256:old".into()),
            ]),
            binary_provenance: vec![
                BinaryProvenance {
                    component: "hubu-server".into(),
                    path: PathBuf::from("/tmp/hubu-server"),
                    product_version: "1".into(),
                    source_commit: "commit".into(),
                    executor_contract: "contract".into(),
                    server_config_schema_version: None,
                },
                BinaryProvenance {
                    component: "gongbu-server".into(),
                    path: PathBuf::from("/tmp/gongbu-server"),
                    product_version: "1".into(),
                    source_commit: "commit".into(),
                    executor_contract: "contract".into(),
                    server_config_schema_version: Some(2),
                },
            ],
            process_log_files: BTreeMap::from([
                (
                    "hubu-server".into(),
                    Some(root.join("runtime/logs/hubu-server.log")),
                ),
                (
                    "gongbu-server".into(),
                    Some(root.join("runtime/logs/gongbu-server.log")),
                ),
            ]),
            restart_impact: Vec::new(),
        }
    }

    #[test]
    fn stale_identity_is_never_signalled_and_may_be_explicitly_forgotten() {
        let temp = tempdir().unwrap();
        let profile = temp.path();
        fs::write(
            profile.join("stack.toml"),
            "schema_version = 1\n[runtime]\n",
        )
        .unwrap();
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let Some(actual_identity) = process_identity(child.id()) else {
            child.kill().unwrap();
            child.wait().unwrap();
            return;
        };
        let state = RuntimeState {
            schema_version: RUNTIME_STATE_SCHEMA_VERSION,
            profile: profile.to_path_buf(),
            generation_id: "generation".into(),
            launch_id: "launch".into(),
            processes: BTreeMap::from([(
                "hubu-server".into(),
                process(
                    "hubu-server",
                    child.id(),
                    format!("{actual_identity} deliberately-wrong"),
                ),
            )]),
        };
        write_runtime_state(profile, &state).unwrap();

        let error = stop_components(profile, ComponentSelection::All, false).unwrap_err();
        assert!(error.to_string().contains("stale ownership metadata"));
        assert!(child.try_wait().unwrap().is_none());

        stop_components(profile, ComponentSelection::All, true).unwrap();
        assert!(!runtime_state_path(profile).exists());
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn hubu_input_change_expands_restart_to_owned_gongbu_dependent() {
        let temp = tempdir().unwrap();
        let profile = temp.path();
        let stack: StackSource = toml::from_str(
            r#"schema_version = 1
[hubu]
ownership = "managed"
[gongbu]
ownership = "managed"
"#,
        )
        .unwrap();
        let manifest = manifest(profile);
        let mut hubu = process("hubu-server", 1, "identity".into());
        hubu.log_file = profile.join("runtime/logs/hubu-server.log");
        let mut gongbu = process("gongbu-server", 2, "identity".into());
        gongbu.log_file = profile.join("runtime/logs/gongbu-server.log");
        let state = RuntimeState {
            schema_version: RUNTIME_STATE_SCHEMA_VERSION,
            profile: profile.to_path_buf(),
            generation_id: "old".into(),
            launch_id: "launch".into(),
            processes: BTreeMap::from([
                ("hubu-server".into(), hubu),
                ("gongbu-server".into(), gongbu),
            ]),
        };

        assert_eq!(
            required_restart_plan(profile, &stack, &manifest, &state).unwrap(),
            vec!["gongbu-server", "hubu-server"]
        );
    }

    #[test]
    fn log_tail_is_bounded_and_filters_execution_correlation() {
        let temp = tempdir().unwrap();
        let log = temp.path().join("hubu.log");
        fs::write(
            &log,
            "old execution-a\nkeep execution-b\nnew execution-a\nlast execution-a\n",
        )
        .unwrap();
        assert_eq!(
            tail_lines(&log, Some("execution-a"), 2).unwrap(),
            vec!["new execution-a", "last execution-a"]
        );
    }

    #[test]
    fn lifecycle_value_options_reject_a_missing_value() {
        for name in ["--component", "--execution-id", "--lines"] {
            let mut args = vec![name.to_owned(), "--profile".to_owned()];
            assert!(take_value(&mut args, name)
                .unwrap_err()
                .to_string()
                .contains("missing value"));
        }
    }

    #[test]
    fn activation_recognizes_the_literal_ipv6_listener() {
        let Ok(listener) = TcpListener::bind("[::1]:0") else {
            return; // IPv6 may be disabled on the test host.
        };
        let address = listener.local_addr().unwrap();
        assert!(managed_endpoint_accepts_connections(&format!(
            "http://{address}"
        )));
        let ambiguous = format!("http://localhost:{}", address.port());
        assert!(stack_bootstrap::executor_socket(&ambiguous).is_none());
    }

    #[test]
    fn activation_refuses_a_reachable_unowned_managed_endpoint() {
        let temp = tempdir().unwrap();
        let profile = temp.path();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let endpoint = toml::Value::String(endpoint).to_string();
        fs::write(
            profile.join("stack.toml"),
            format!("schema_version = 1\n[hubu]\nownership = \"managed\"\nendpoint = {endpoint}\n"),
        )
        .unwrap();
        let error = ensure_profile_stopped(profile).unwrap_err().to_string();
        assert!(error.contains("no ownership metadata"));
        assert!(error.contains("hubu-server"));
        drop(listener);

        // A freed ephemeral port can be reused by a concurrently running test, so
        // assert the unreachable case against port 0, which no listener can occupy.
        fs::write(
            profile.join("stack.toml"),
            "schema_version = 1\n[hubu]\nownership = \"managed\"\nendpoint = \"http://127.0.0.1:0\"\n",
        )
        .unwrap();
        ensure_profile_stopped(profile).unwrap();
    }

    #[test]
    fn activation_refuses_the_reachable_active_endpoint_after_a_source_endpoint_change() {
        let temp = tempdir().unwrap();
        let profile = temp.path();
        fs::write(
            profile.join("stack.toml"),
            "schema_version = 1\n[hubu]\nownership = \"managed\"\nendpoint = \"http://127.0.0.1:1\"\n",
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let active_endpoint = format!("http://{}", listener.local_addr().unwrap());
        let generation_id = "a".repeat(64);
        let generated = profile.join("generated");
        let generation = generated.join("generations").join(&generation_id);
        fs::create_dir_all(&generation).unwrap();
        let handoff = CodexHandoff {
            schema_version: 2,
            mcp_server: PathBuf::from("/tmp/hubu-unified-mcp"),
            hubu_endpoint: active_endpoint.clone(),
            hubu_token_file: PathBuf::from("/tmp/hubu-auth"),
            agent_token_file: Some(PathBuf::from("/tmp/hubu-agent")),
            _approval_token_file: None,
            _reconciliation_token_file: None,
            operation_state_path: PathBuf::from("/tmp/hubu-unified-operations.sqlite3"),
            gongbu_endpoint: Some("http://127.0.0.1:2".into()),
            gongbu_token_file: Some(PathBuf::from("/tmp/gongbu-caller")),
        };
        let handoff_bytes = serde_json::to_vec_pretty(&handoff).unwrap();
        let launch_bytes = b"{}\n";
        fs::write(generation.join("client-handoff.json"), &handoff_bytes).unwrap();
        fs::write(generation.join("hubu-launch.json"), launch_bytes).unwrap();
        let active = ActiveManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            generation_id: generation_id.clone(),
            generation: format!("generations/{generation_id}"),
            source_schema_versions: BTreeMap::new(),
            source_digests: BTreeMap::new(),
            generated_file_digests: BTreeMap::from([
                ("client-handoff.json".into(), digest(&handoff_bytes)),
                ("hubu-launch.json".into(), digest(launch_bytes)),
            ]),
            binary_provenance: Vec::new(),
            process_log_files: BTreeMap::new(),
            restart_impact: Vec::new(),
        };
        fs::write(
            generated.join("active-manifest.json"),
            serde_json::to_vec_pretty(&active).unwrap(),
        )
        .unwrap();

        let error = ensure_profile_stopped(profile).unwrap_err().to_string();
        assert!(error.contains("active generation"));
        assert!(error.contains(&active_endpoint));
    }

    #[test]
    fn lifecycle_lock_rejects_a_concurrent_mutation_and_releases_on_drop() {
        let temp = tempdir().unwrap();
        let first = acquire_lifecycle_lock(temp.path()).unwrap();
        assert!(acquire_lifecycle_lock(temp.path())
            .unwrap_err()
            .to_string()
            .contains("already operating"));
        drop(first);

        // A child spawned concurrently by another test inherits this lock's open file
        // description between fork and exec, so the flock can briefly outlive the drop.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match acquire_lifecycle_lock(temp.path()) {
                Ok(_) => break,
                Err(error)
                    if error.to_string().contains("already operating")
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("lifecycle lock was not released: {error:#}"),
            }
        }
    }

    #[test]
    fn live_owned_record_blocks_duplicate_spawn() {
        let state = RuntimeState {
            schema_version: RUNTIME_STATE_SCHEMA_VERSION,
            profile: PathBuf::from("/tmp/profile"),
            generation_id: "generation".into(),
            launch_id: "launch".into(),
            processes: BTreeMap::from([(
                "hubu-server".into(),
                process("hubu-server", 42, "identity".into()),
            )]),
        };
        assert!(refuse_duplicate_owned_spawn(&state, "hubu-server")
            .unwrap_err()
            .to_string()
            .contains("duplicate"));
        assert!(refuse_duplicate_owned_spawn(&state, "gongbu-server").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn launcher_log_rejects_a_symlink() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let target = temp.path().join("target.log");
        let link = temp.path().join("launcher.log");
        fs::write(&target, "do-not-append").unwrap();
        symlink(&target, &link).unwrap();
        assert!(open_append_secure(&link)
            .unwrap_err()
            .to_string()
            .contains("symlinked launcher log"));
        assert_eq!(fs::read_to_string(target).unwrap(), "do-not-append");
    }

    #[test]
    fn hubu_stderr_uses_a_distinct_truncated_capture_file() {
        let temp = tempdir().unwrap();
        let structured = temp.path().join("logs/hubu.jsonl");
        let stderr = hubu_stderr_log_file(temp.path());
        assert_ne!(stderr, structured);
        fs::create_dir_all(stderr.parent().unwrap()).unwrap();
        fs::write(&stderr, "old diagnostics").unwrap();

        drop(open_truncate_secure(&stderr).unwrap());

        assert_eq!(fs::metadata(stderr).unwrap().len(), 0);
    }

    #[test]
    fn failed_start_rollback_terminates_only_recorded_children_and_clears_state() {
        #[cfg(unix)]
        use std::os::unix::process::CommandExt;

        let temp = tempdir().unwrap();
        let profile = temp.path();
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn().unwrap();
        let record = process("hubu-server", child.id(), "rollback-owned-child".into());
        let mut state = RuntimeState {
            schema_version: RUNTIME_STATE_SCHEMA_VERSION,
            profile: profile.to_path_buf(),
            generation_id: "generation".into(),
            launch_id: "launch".into(),
            processes: BTreeMap::from([("hubu-server".into(), record.clone())]),
        };
        write_runtime_state(profile, &state).unwrap();
        let mut started = vec![StartedProcess { record, child }];

        rollback_started_processes(profile, &mut state, &mut started);

        assert!(state.processes.is_empty());
        assert!(!runtime_state_path(profile).exists());
        assert!(started[0].child.try_wait().unwrap().is_some());
    }
}
