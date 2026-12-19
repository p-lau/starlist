use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use regex::Regex;
use rmcp::ServiceExt;
use starlist::collector::{self, DEFAULT_MARKER_REGEX, Pipeline};
use starlist::redact::Redactor;
use starlist::server::LogServer;
use starlist::store::Store;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[derive(Parser)]
#[command(
    name = "starlist",
    version,
    about = "Watches your app's logs and serves distilled, redacted summaries to AI agents over MCP."
)]
#[command(args_override_self = true)]
struct Cli {
    /// Settings file for serve, collect, mcp, ingest, export and mark. Default:
    /// ./starlist.toml if there is one (see `starlist init`).
    #[arg(long, global = true, env = "STARLIST_CONFIG")]
    config: Option<PathBuf>,
    /// Don't read starlist.toml.
    #[arg(long, global = true)]
    no_config: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Find this project's logs, write starlist.toml, and set up your agent's
    /// MCP client (Codex, Claude Code, Cursor, VS Code, Gemini CLI). Asks before changing
    /// existing files.
    Init {
        /// The project directory.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Don't ask: use what was found and write everything, overwriting existing
        /// settings. Without it and without a terminal, only new files are written.
        #[arg(long, short)]
        yes: bool,
        /// Show what would be written, and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Clients to set up: codex, claude-code, cursor, vscode, gemini (comma-separated),
        /// or "none". Default: the ones the project already uses, else Claude Code.
        #[arg(long)]
        client: Option<String>,
        /// Have the agent start starlist itself over stdio instead of connecting to a
        /// running `starlist serve`.
        #[arg(long)]
        stdio: bool,
        /// Address `starlist serve` listens on.
        #[arg(long, default_value = "127.0.0.1:7341")]
        http: String,
    },
    /// Collect logs and serve MCP from the same process (the usual way to run it).
    Serve {
        #[command(flatten)]
        src: SourceArgs,
        #[command(flatten)]
        mcp: McpArgs,
        #[command(flatten)]
        alerts: AlertArgs,
    },
    /// Collect logs only; run `starlist mcp` separately against the same --db.
    Collect {
        #[command(flatten)]
        src: SourceArgs,
        #[command(flatten)]
        alerts: AlertArgs,
    },
    /// Serve MCP from an existing database without collecting.
    Mcp {
        #[arg(long, default_value = "starlist.db")]
        db: PathBuf,
        #[command(flatten)]
        mcp: McpArgs,
        #[command(flatten)]
        alerts: AlertArgs,
    },
    /// Import existing log files from the beginning, then exit.
    Ingest {
        files: Vec<PathBuf>,
        #[command(flatten)]
        opts: PipelineArgs,
    },
    /// Write patterns, hourly counts, field percentiles and markers as
    /// newline-delimited JSON to stdout.
    Export {
        /// How far back: a duration ("30d"), an ISO time or a marker name.
        #[arg(long, default_value = "30d")]
        since: String,
        #[arg(long, default_value = "starlist.db")]
        db: PathBuf,
    },
    /// Run a hub that collectors push to (`--hub URL --service NAME`), and
    /// serve MCP, the API and the dashboard over all of their services.
    #[cfg_attr(not(feature = "hub"), command(hide = true))]
    Hub {
        /// Directory for the hub's databases, one per service, and its tokens.
        #[arg(long, default_value = "starlist-hub")]
        dir: PathBuf,
        /// Disk space per service for recent redacted lines (get_request, get_context).
        #[arg(long, default_value = "20MB", value_parser = parse_size)]
        raw_size: i64,
        /// Keep no raw lines from any collector.
        #[arg(long)]
        no_raw: bool,
        /// How long to keep 10-second counts; older ones are kept per hour.
        #[arg(long, default_value = "7d")]
        retention: String,
        /// How long to keep hourly counts and metrics.
        #[arg(long, default_value = "400d")]
        history: String,
        /// Most patterns to keep (0 = no limit). Above it, rarely seen patterns go first, then the least recently seen; patterns with a state, timing or manual split, and errors from the last 7 days, are kept. Applied by serve, collect and hub, not ingest.
        #[arg(long, default_value_t = 10000)]
        max_patterns: usize,
        #[command(flatten)]
        mcp: McpArgs,
        #[command(flatten)]
        alerts: AlertArgs,
    },
    /// Create a token a collector uses to push one service to a hub.
    #[cfg_attr(not(feature = "hub"), command(hide = true))]
    HubToken {
        service: String,
        /// The hub's directory.
        #[arg(long, default_value = "starlist-hub")]
        dir: PathBuf,
    },
    /// Record a named marker (for example a deploy) at the current time.
    Mark {
        name: String,
        #[arg(long)]
        note: Option<String>,
        /// When it happened, if not now: ISO time or duration back from now ("5m").
        #[arg(long)]
        at: Option<String>,
        /// Mark a release going live; patterns first seen after it are attributed to it.
        #[arg(long)]
        deploy: bool,
        #[arg(long, default_value = "starlist.db")]
        db: PathBuf,
    },
}

#[derive(Args, Clone)]
struct AlertArgs {
    /// POST a JSON alert here when a new or spiking ERROR/FATAL pattern appears
    /// (for setups without a connected agent).
    #[arg(long, env = "STARLIST_NOTIFY_URL")]
    notify_url: Option<String>,
    /// Turn off alerts: no resource subscriptions and no webhook.
    #[arg(long)]
    no_alerts: bool,
}

impl AlertArgs {
    /// Start the alert watcher if anything can receive alerts.
    fn start(
        &self,
        store: &Arc<Store>,
        serving_mcp: bool,
    ) -> Option<Arc<starlist::alerts::Alerts>> {
        if self.no_alerts || (!serving_mcp && self.notify_url.is_none()) {
            return None;
        }
        let cfg = starlist::alerts::AlertConfig {
            notify_url: self.notify_url.clone(),
            ..Default::default()
        };
        Some(starlist::alerts::spawn_watcher(store.clone(), cfg))
    }
}

#[derive(Args, Clone)]
struct PipelineArgs {
    /// SQLite file for patterns and counts.
    #[arg(long, default_value = "starlist.db")]
    db: PathBuf,
    /// Extra regex to redact (repeatable).
    #[arg(long = "redact")]
    redact: Vec<String>,
    /// Keep IPv4 addresses instead of redacting them.
    #[arg(long)]
    keep_ips: bool,
    /// Regex with a (?P<name>...) group that marks a deploy when it matches a log line.
    #[arg(long, default_value = DEFAULT_MARKER_REGEX)]
    marker_regex: String,
    /// Turn off deploy detection from log lines.
    #[arg(long)]
    no_auto_markers: bool,
    /// UTC offset for log timestamps that have no zone, like "+02:00" or "-0800". Default UTC.
    #[arg(long, value_parser = parse_tz)]
    log_tz: Option<i32>,
    /// Path prefix to strip from code locations so they match your repository,
    /// like "/app" in a container (repeatable).
    #[arg(long = "source-root")]
    source_roots: Vec<String>,
    /// Disk space for recent redacted lines that get_context reads, like "20MB" or "1GB".
    #[arg(long, default_value = "20MB", value_parser = parse_size)]
    raw_size: i64,
    /// Extra field that holds a request ID, beyond trace_id, request_id,
    /// traceparent and similar (repeatable, any spelling).
    #[arg(long = "request-key")]
    request_keys: Vec<String>,
    /// Keep no raw lines (get_context and get_request are then unavailable) and delete any already stored.
    #[arg(long)]
    no_raw: bool,
    /// Put every line matching this regex into one pattern, named by its (?P<name>...)
    /// group if it has one (repeatable). Checked against the redacted first line.
    #[arg(long = "group")]
    groups: Vec<String>,
    /// Numeric field to keep percentiles of, like "duration_ms" or "latency"
    /// (repeatable). Read from `key=1.5`, `key: 1.5` and JSON.
    #[arg(long = "metric")]
    metrics: Vec<String>,
    /// Merge patterns that differ in one word once it has taken this many values (0 turns merging off).
    #[arg(long, default_value_t = starlist::merge::DEFAULT_THRESHOLD)]
    merge_after: usize,
}

#[derive(Args, Clone)]
struct SourceArgs {
    /// Log file to follow (repeatable). Survives rotation.
    #[arg(long = "file")]
    files: Vec<PathBuf>,
    /// Read logs from stdin, e.g. `npm start | starlist serve --stdin --tee`.
    #[arg(long)]
    stdin: bool,
    /// With --stdin, also print the logs to stdout.
    #[arg(long)]
    tee: bool,
    /// Docker container to follow, by name or ID (repeatable). Survives restarts
    /// and re-creation. `STARLIST_DOCKER=podman` uses Podman.
    #[arg(long = "docker")]
    #[cfg_attr(not(feature = "docker"), arg(hide = true))]
    docker: Vec<String>,
    /// Follow every running container with this label, "KEY" or "KEY=VALUE"
    /// (repeatable), including containers started later.
    #[arg(long = "docker-label")]
    #[cfg_attr(not(feature = "docker"), arg(hide = true))]
    docker_labels: Vec<String>,
    /// systemd unit to follow through journald, like "api.service" (repeatable).
    #[arg(long = "journald")]
    #[cfg_attr(not(feature = "journald"), arg(hide = true))]
    journald: Vec<String>,
    /// Kubernetes pods to follow (repeatable): "deployment/NAME" (also
    /// statefulset/, daemonset/, job/) or a label selector like "app=api".
    /// New pods are picked up, restarted containers followed again.
    #[arg(long = "k8s")]
    #[cfg_attr(not(feature = "kubernetes"), arg(hide = true))]
    k8s: Vec<String>,
    /// Namespace for --k8s; default is the kubectl context's.
    #[arg(long = "k8s-namespace")]
    #[cfg_attr(not(feature = "kubernetes"), arg(hide = true))]
    k8s_namespace: Option<String>,
    /// Receive OTLP logs over HTTP at this address, like "127.0.0.1:4318"
    /// (exporters send to http://ADDR/v1/logs).
    #[arg(long)]
    #[cfg_attr(not(feature = "otel"), arg(hide = true))]
    otlp: Option<String>,
    /// Require `Authorization: Bearer TOKEN` on --otlp. Needed beyond localhost.
    #[arg(long, env = "STARLIST_OTLP_TOKEN", hide_env_values = true)]
    #[cfg_attr(not(feature = "otel"), arg(hide = true))]
    otlp_token: Option<String>,
    /// Loki to read logs from, like "http://loki:3100" (with --loki-query).
    #[arg(long, env = "STARLIST_LOKI_URL")]
    #[cfg_attr(not(feature = "loki"), arg(hide = true))]
    loki: Option<String>,
    /// LogQL log query for --loki, like '{app="api"}'.
    #[arg(long)]
    #[cfg_attr(not(feature = "loki"), arg(hide = true))]
    loki_query: Option<String>,
    /// Token for --loki: sent as a bearer token, or as the password with --loki-user.
    #[arg(long, env = "STARLIST_LOKI_TOKEN", hide_env_values = true)]
    #[cfg_attr(not(feature = "loki"), arg(hide = true))]
    loki_token: Option<String>,
    /// User for basic auth to --loki (Grafana Cloud uses this).
    #[arg(long)]
    #[cfg_attr(not(feature = "loki"), arg(hide = true))]
    loki_user: Option<String>,
    /// Tenant for a multi-tenant Loki (X-Scope-OrgID).
    #[arg(long)]
    #[cfg_attr(not(feature = "loki"), arg(hide = true))]
    loki_org: Option<String>,
    /// Read from the beginning instead of only new lines: whole files, all of a
    /// container's or pod's logs, a unit's journal, the last hour of Loki.
    #[arg(long)]
    from_start: bool,
    /// How long to keep 10-second counts, like "7d". Older counts are kept per hour.
    #[arg(long, default_value = "7d")]
    retention: String,
    /// How long to keep hourly counts and metrics, like "400d".
    #[arg(long, default_value = "400d")]
    history: String,
    /// Most patterns to keep (0 = no limit). Above it, rarely seen patterns go first, then the least recently seen; patterns with a state, timing or manual split, and errors from the last 7 days, are kept. Applied by serve, collect and hub, not ingest.
    #[arg(long, default_value_t = 10000)]
    max_patterns: usize,
    /// Version of the app being watched, recorded as a deploy marker at startup
    /// (when it differs from the release already live).
    #[arg(long, env = "STARLIST_VERSION")]
    app_version: Option<String>,
    /// Environment this collector watches, like "production" or "staging".
    #[arg(long, env = "STARLIST_ENV")]
    env: Option<String>,
    /// Also push to this hub, like "https://hub.internal:7341" (see `starlist hub`).
    #[arg(long, env = "STARLIST_HUB")]
    hub: Option<String>,
    /// This app's name at the hub, like "api" or "pricing". Replicas share it.
    #[arg(long, env = "STARLIST_SERVICE")]
    service: Option<String>,
    /// Push token from `starlist hub-token SERVICE`.
    #[arg(long, env = "STARLIST_HUB_TOKEN", hide_env_values = true)]
    hub_token: Option<String>,
    /// Most data kept waiting while the hub is unreachable; the oldest is dropped beyond it.
    #[arg(long, default_value = "200MB", value_parser = parse_size)]
    hub_buffer: i64,
    #[command(flatten)]
    opts: PipelineArgs,
}

#[derive(Args, Clone)]
struct McpArgs {
    /// Serve MCP over stdio instead of HTTP (the agent launches starlist itself).
    #[arg(long)]
    stdio: bool,
    /// Address for MCP over HTTP; the endpoint is http://ADDR/mcp.
    #[arg(long, default_value = "127.0.0.1:7341")]
    http: String,
    /// Require `Authorization: Bearer TOKEN` on HTTP. When listening beyond localhost
    /// without one, a token is generated and saved next to the database (`<db>.token`).
    #[arg(long, env = "STARLIST_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Host names clients use to reach this server (repeatable). Only needed to keep
    /// Host-header checks on when listening beyond localhost.
    #[arg(long = "allowed-host")]
    allowed_hosts: Vec<String>,
    /// Don't serve the JSON API at /api/v1 (MCP only).
    #[arg(long)]
    no_api: bool,
    /// Return log text to agents as is, without defanging text that reads like
    /// instructions to an agent (prompt injection).
    #[arg(long)]
    no_injection_guard: bool,
    /// Let a web UI on this origin call the API from a browser, like
    /// "http://localhost:5173" (repeatable). Off by default.
    #[arg(long = "cors-origin")]
    cors_origins: Vec<String>,
    /// Don't serve the dashboard at http://ADDR/.
    #[arg(long)]
    #[cfg_attr(not(feature = "dashboard"), arg(hide = true))]
    no_dashboard: bool,
    /// Serve Prometheus metrics at http://ADDR/metrics (same token as the API).
    #[arg(long)]
    #[cfg_attr(not(feature = "prometheus"), arg(hide = true))]
    prometheus: bool,
    /// MCP tools to offer: "all" (default), "core" (diagnose, whats_new, get_pattern,
    /// get_context, get_request, verify_fix) or a comma-separated list of names. Fewer
    /// tools cost an agent fewer tokens on every turn.
    #[arg(long, default_value = "all")]
    tools: String,
}

impl McpArgs {
    /// The tools to offer, or None for all of them.
    fn tool_set(&self) -> Result<Option<Vec<String>>> {
        let all = LogServer::tool_names();
        let wanted: Vec<String> = match self.tools.trim() {
            "" | "all" => return Ok(None),
            "core" => starlist::server::CORE_TOOLS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            list => list.split(',').map(|s| s.trim().to_string()).collect(),
        };
        if let Some(bad) = wanted.iter().find(|w| !all.contains(w)) {
            bail!(
                "unknown tool '{bad}' in --tools; tools are: {}",
                all.join(", ")
            );
        }
        Ok(Some(wanted))
    }
}

fn parse_size(s: &str) -> Result<i64, String> {
    let t = s.trim().to_ascii_uppercase();
    let (num, mult) = [
        ("GB", 1i64 << 30),
        ("MB", 1 << 20),
        ("KB", 1 << 10),
        ("B", 1),
    ]
    .iter()
    .find_map(|(u, m)| t.strip_suffix(u).map(|n| (n.trim().to_string(), *m)))
    .unwrap_or((t.clone(), 1));
    num.parse::<f64>()
        .ok()
        .filter(|n| *n >= 0.0)
        .map(|n| (n * mult as f64) as i64)
        .ok_or_else(|| format!("'{s}' is not a size; use something like 20MB"))
}

fn parse_tz(s: &str) -> Result<i32, String> {
    starlist::pattern::parse_utc_offset(s)
        .ok_or_else(|| format!("'{s}' is not a UTC offset; use e.g. UTC, +02:00 or -0800"))
}

fn is_loopback(addr: &str) -> bool {
    match addr.parse::<std::net::SocketAddr>() {
        Ok(a) => a.ip().is_loopback(),
        Err(_) => addr
            .split(':')
            .next()
            .is_some_and(|h| h.eq_ignore_ascii_case("localhost")),
    }
}

/// The token to require, if any. Listening beyond localhost always needs one.
fn resolve_token(mcp: &McpArgs, db: &Path) -> Result<Option<String>> {
    if let Some(t) = &mcp.token {
        if t.trim().len() < 16 {
            bail!("--token should be at least 16 characters");
        }
        return Ok(Some(t.trim().to_string()));
    }
    if is_loopback(&mcp.http) {
        return Ok(None);
    }
    let path = db.with_extension("token");
    if let Ok(t) = std::fs::read_to_string(&path) {
        eprintln!("starlist: requiring the bearer token in {}", path.display());
        return Ok(Some(t.trim().to_string()));
    }
    let t = starlist::http::generate_token()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    use std::io::Write;
    opts.open(&path)
        .and_then(|mut f| f.write_all(t.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))?;
    eprintln!(
        "starlist: listening beyond localhost, so a bearer token is required. Generated one in {}",
        path.display()
    );
    Ok(Some(t))
}

fn open_store(db: &PathBuf) -> Result<Arc<Store>> {
    if let Some(dir) = db.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    Ok(Arc::new(
        Store::open(db).with_context(|| format!("opening {}", db.display()))?,
    ))
}

fn pipeline(opts: &PipelineArgs, store: Arc<Store>) -> Result<Pipeline> {
    let extra = opts
        .redact
        .iter()
        .map(|r| Regex::new(r))
        .collect::<Result<Vec<_>, _>>()
        .context("bad --redact regex")?;
    let marker = if opts.no_auto_markers {
        None
    } else {
        Some(Regex::new(&opts.marker_regex).context("bad --marker-regex")?)
    };
    let groups = opts
        .groups
        .iter()
        .map(|r| Regex::new(r))
        .collect::<Result<Vec<_>, _>>()
        .context("bad --group regex")?;
    let merge = (opts.merge_after > 0).then_some(opts.merge_after);
    store.set_raw_cap((!opts.no_raw).then_some(opts.raw_size))?;
    Ok(
        Pipeline::with_merging(store, Redactor::new(!opts.keep_ips, extra), marker, merge)
            .with_log_tz(opts.log_tz.unwrap_or(0))
            .with_source_roots(opts.source_roots.clone())
            .with_request_keys(&opts.request_keys)
            .with_groups(groups)
            .with_metrics(
                starlist::metrics::Fields::new(&opts.metrics).context("bad --metric name")?,
            ),
    )
}

/// Start collection threads. Returns a handle that finishes when stdin closes (if reading stdin).
fn start_collection(
    src: &SourceArgs,
    store: Arc<Store>,
) -> Result<Option<std::thread::JoinHandle<()>>> {
    check_sources(src)?;
    if let Some(url) = src.hub.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        let service = src
            .service
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("--hub needs --service NAME (or STARLIST_SERVICE)")?;
        if !starlist::push::valid_service(service) {
            bail!("--service '{service}': use letters, digits, '-', '_' and '.'");
        }
        let token = src
            .hub_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .context("--hub needs --hub-token (or STARLIST_HUB_TOKEN); create one on the hub with `starlist hub-token SERVICE`")?;
        if !url.starts_with("https://")
            && !is_loopback(
                url.trim_start_matches("http://")
                    .split('/')
                    .next()
                    .unwrap_or(""),
            )
        {
            eprintln!(
                "starlist: warning: pushing to {url} without TLS; put the hub behind https unless this network is trusted"
            );
        }
        store.enable_outbox(src.hub_buffer, src.opts.no_raw);
        starlist::push::spawn_pusher(
            store.clone(),
            starlist::push::HubTarget {
                url: url.to_string(),
                service: service.to_string(),
                token: token.to_string(),
            },
        )
        .map_err(anyhow::Error::msg)?;
        eprintln!("starlist: pushing to {url} as service '{service}'");
    }
    let retention =
        starlist::analysis::parse_duration(&src.retention).context("bad --retention")?;
    let history = starlist::analysis::parse_duration(&src.history)
        .context("bad --history")?
        .max(retention);
    store.set_meta("retention_secs", Some(&retention.to_string()))?;
    store.set_meta("history_secs", Some(&history.to_string()))?;
    collector::spawn_pruner(store.clone(), retention, history, src.max_patterns);
    if let Some(v) = src
        .app_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        && store.add_deploy(v, starlist::analysis::now(), None)?
    {
        eprintln!("starlist: deploy marker {v}");
    }
    if let Some(env) = src.env.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        store.set_meta("env", Some(env))?;
    }
    let p = Arc::new(pipeline(&src.opts, store)?);
    static STOP: AtomicBool = AtomicBool::new(false);
    for f in &src.files {
        let (p, f, from_start) = (p.clone(), f.clone(), src.from_start);
        eprintln!("starlist: following {}", f.display());
        std::thread::spawn(move || collector::tail_file(&p, f, from_start, false, &STOP));
    }
    start_sources(src, &p, &STOP)?;
    if src.stdin {
        let (p, tee) = (p.clone(), src.tee);
        return Ok(Some(std::thread::spawn(move || {
            collector::read_stdin(&p, tee)
        })));
    }
    Ok(None)
}

/// Fail early on sources that weren't built in or are missing a setting.
fn check_sources(src: &SourceArgs) -> Result<()> {
    let none = src.files.is_empty()
        && !src.stdin
        && src.docker.is_empty()
        && src.docker_labels.is_empty()
        && src.journald.is_empty()
        && src.k8s.is_empty()
        && src.otlp.is_none()
        && src.loki.is_none();
    if none {
        bail!(
            "nothing to collect: pass --file PATH, --stdin, --docker NAME, --docker-label KEY=VALUE, \
             --journald UNIT, --k8s TARGET, --otlp ADDR or --loki URL"
        );
    }
    let missing = [
        (
            !src.docker.is_empty() || !src.docker_labels.is_empty(),
            cfg!(feature = "docker"),
            "--docker",
            "docker",
        ),
        (
            !src.journald.is_empty(),
            cfg!(feature = "journald"),
            "--journald",
            "journald",
        ),
        (
            !src.k8s.is_empty(),
            cfg!(feature = "kubernetes"),
            "--k8s",
            "kubernetes",
        ),
        (src.otlp.is_some(), cfg!(feature = "otel"), "--otlp", "otel"),
        (src.loki.is_some(), cfg!(feature = "loki"), "--loki", "loki"),
    ];
    if let Some((_, _, flag, feature)) = missing.iter().find(|(used, built, ..)| *used && !*built) {
        bail!("{flag}: this starlist was built without the `{feature}` feature");
    }
    if src.loki.is_some()
        && src
            .loki_query
            .as_deref()
            .is_none_or(|q| q.trim().is_empty())
    {
        bail!("--loki needs --loki-query, like '{{app=\"api\"}}'");
    }
    if let Some(addr) = &src.otlp
        && !is_loopback(addr)
        && src
            .otlp_token
            .as_deref()
            .is_none_or(|t| t.trim().len() < 16)
    {
        bail!("--otlp beyond localhost needs --otlp-token (at least 16 characters)");
    }
    Ok(())
}

/// Start the sources other than files and stdin.
#[allow(unused_variables)]
fn start_sources(src: &SourceArgs, p: &Arc<Pipeline>, stop: &'static AtomicBool) -> Result<()> {
    use starlist::sources::Start;
    let first = if src.from_start {
        Start::All
    } else {
        Start::New
    };
    #[cfg(feature = "docker")]
    {
        for name in &src.docker {
            let (p, name) = (p.clone(), name.clone());
            std::thread::spawn(move || {
                starlist::sources::docker::follow_container(p, name, first, stop)
            });
        }
        for label in &src.docker_labels {
            let (p, label) = (p.clone(), label.clone());
            std::thread::spawn(move || {
                starlist::sources::docker::follow_label(p, label, first, stop)
            });
        }
    }
    #[cfg(feature = "journald")]
    for unit in &src.journald {
        let (p, unit) = (p.clone(), unit.clone());
        std::thread::spawn(move || starlist::sources::journald::follow_unit(p, unit, first, stop));
    }
    #[cfg(feature = "kubernetes")]
    for target in &src.k8s {
        let (p, target, ns) = (p.clone(), target.clone(), src.k8s_namespace.clone());
        std::thread::spawn(move || {
            starlist::sources::kubernetes::follow(p, target, ns, first, stop)
        });
    }
    #[cfg(feature = "loki")]
    if let Some(url) = &src.loki {
        let cfg = starlist::sources::loki::LokiConfig {
            url: url.trim().to_string(),
            query: src.loki_query.clone().unwrap_or_default(),
            token: src.loki_token.clone().filter(|t| !t.trim().is_empty()),
            user: src.loki_user.clone().filter(|u| !u.trim().is_empty()),
            org: src.loki_org.clone().filter(|o| !o.trim().is_empty()),
        };
        let (p, from_start) = (p.clone(), src.from_start);
        std::thread::spawn(move || starlist::sources::loki::follow(&p, cfg, from_start, stop));
    }
    #[cfg(feature = "otel")]
    if let Some(addr) = &src.otlp {
        let listener =
            std::net::TcpListener::bind(addr).with_context(|| format!("binding --otlp {addr}"))?;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(listener)?;
        eprintln!(
            "starlist: receiving OTLP logs at http://{}/v1/logs",
            listener.local_addr()?
        );
        let token = src
            .otlp_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        let app = starlist::sources::otel::router(p.clone(), token);
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                eprintln!("starlist: OTLP receiver stopped: {e}");
            }
        });
    }
    Ok(())
}

async fn run_mcp(
    store: Arc<Store>,
    mcp: &McpArgs,
    db: &Path,
    alerts: Option<Arc<starlist::alerts::Alerts>>,
) -> Result<()> {
    if mcp.stdio {
        eprintln!("starlist: serving MCP over stdio");
        let svc = LogServer::new(store)
            .with_guard(!mcp.no_injection_guard)
            .with_alerts(alerts)
            .with_tools(mcp.tool_set()?.as_deref())
            .serve(rmcp::transport::stdio())
            .await?;
        svc.waiting().await?;
        return Ok(());
    }
    let cfg = http_config(mcp, db, alerts)?;
    serve_http(starlist::http::app(store, cfg), mcp).await
}

fn http_config(
    mcp: &McpArgs,
    db: &Path,
    alerts: Option<Arc<starlist::alerts::Alerts>>,
) -> Result<starlist::http::HttpConfig> {
    let api = !mcp.no_api;
    if mcp.prometheus && !cfg!(feature = "prometheus") {
        bail!("--prometheus: this starlist was built without the `prometheus` feature");
    }
    Ok(starlist::http::HttpConfig {
        token: resolve_token(mcp, db)?,
        allowed_hosts: mcp.allowed_hosts.clone(),
        alerts,
        api,
        cors_origins: mcp.cors_origins.clone(),
        dashboard: api && !mcp.no_dashboard,
        prometheus: mcp.prometheus,
        tools: mcp.tool_set()?,
        injection_guard: !mcp.no_injection_guard,
    })
}

async fn serve_http(router: axum::Router, mcp: &McpArgs) -> Result<()> {
    let api = !mcp.no_api;
    let listener = tokio::net::TcpListener::bind(&mcp.http)
        .await
        .with_context(|| format!("binding {}", mcp.http))?;
    let addr = listener.local_addr()?;
    eprintln!("starlist: MCP endpoint http://{addr}/mcp");
    if api {
        eprintln!("starlist: JSON API http://{addr}/api/v1");
        #[cfg(feature = "dashboard")]
        if !mcp.no_dashboard {
            let note = if starlist::dashboard::embedded() {
                ""
            } else {
                " (not built into this binary; see dashboard/README.md)"
            };
            eprintln!("starlist: dashboard http://{addr}/{note}");
        }
    }
    if mcp.prometheus {
        eprintln!("starlist: Prometheus metrics http://{addr}/metrics");
    }
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    use clap::CommandFactory;
    if let Some(path) = starlist::config::apply(&Cli::command(), &mut args)? {
        eprintln!("starlist: settings from {}", path.display());
    }
    let cli = Cli::parse_from(args);
    match cli.cmd {
        Cmd::Init {
            dir,
            yes,
            dry_run,
            client,
            stdio,
            http,
        } => {
            let clients = match client.as_deref().map(str::trim) {
                None | Some("") => None,
                Some("none") => Some(vec![]),
                Some(list) => Some(
                    list.split(',')
                        .map(|c| {
                            starlist::init::Client::parse(c).with_context(|| {
                                format!("unknown client '{c}'; use codex, claude-code, cursor, vscode or gemini")
                            })
                        })
                        .collect::<Result<Vec<_>>>()?,
                ),
            };
            let opts = starlist::init::Options {
                dir,
                yes,
                dry_run,
                clients,
                stdio,
                http,
            };
            starlist::init::run(
                &opts,
                &starlist::init::run_command,
                &mut starlist::init::Terminal,
            )?;
            Ok(())
        }
        Cmd::Serve { src, mcp, alerts } => {
            if mcp.stdio && src.stdin {
                bail!(
                    "--stdin can't be combined with --stdio (both use standard input); use HTTP or --file"
                );
            }
            let store = open_store(&src.opts.db)?;
            start_collection(&src, store.clone())?;
            let alerts = alerts.start(&store, true);
            run_mcp(store, &mcp, &src.opts.db, alerts).await
        }
        Cmd::Collect { src, alerts } => {
            let store = open_store(&src.opts.db)?;
            let _alerts = alerts.start(&store, false);
            match start_collection(&src, store)? {
                Some(h) => {
                    let _ = tokio::task::spawn_blocking(move || h.join()).await;
                }
                None => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
            Ok(())
        }
        Cmd::Mcp { db, mcp, alerts } => {
            let store = open_store(&db)?;
            let alerts = alerts.start(&store, true);
            run_mcp(store, &mcp, &db, alerts).await
        }
        Cmd::Ingest { files, opts } => {
            let store = open_store(&opts.db)?;
            let p = pipeline(&opts, store)?;
            let stop = AtomicBool::new(false);
            for f in files {
                collector::tail_file(&p, f.clone(), true, true, &stop);
                eprintln!("starlist: imported {}", f.display());
            }
            Ok(())
        }
        #[cfg(feature = "hub")]
        Cmd::Hub {
            dir,
            raw_size,
            no_raw,
            retention,
            history,
            max_patterns,
            mcp,
            alerts,
        } => {
            let hub = Arc::new(
                starlist::hub::Hub::open(&dir, (!no_raw).then_some(raw_size))
                    .map_err(anyhow::Error::msg)?,
            );
            let retention =
                starlist::analysis::parse_duration(&retention).context("bad --retention")?;
            let history = starlist::analysis::parse_duration(&history)
                .context("bad --history")?
                .max(retention);
            hub.spawn_pruner(retention, history, max_patterns);
            let names = hub.names();
            eprintln!(
                "starlist: hub in {} with {} service(s){}",
                dir.display(),
                names.len(),
                if names.is_empty() {
                    String::new()
                } else {
                    format!(": {}", names.join(", "))
                }
            );
            let alert_cfg = (!alerts.no_alerts && (!mcp.stdio || alerts.notify_url.is_some()))
                .then(|| starlist::alerts::AlertConfig {
                    notify_url: alerts.notify_url.clone(),
                    ..Default::default()
                });
            if let Some(cfg) = alert_cfg {
                starlist::hub::spawn_alerts(hub.clone(), cfg);
            }
            if mcp.stdio {
                eprintln!(
                    "starlist: serving hub MCP over stdio (collectors can't push over stdio)"
                );
                let svc = starlist::hub::HubServer::new(hub)
                    .with_guard(!mcp.no_injection_guard)
                    .serve(rmcp::transport::stdio())
                    .await?;
                svc.waiting().await?;
                return Ok(());
            }
            let cfg = http_config(&mcp, &dir.join("hub.db"), None)?;
            eprintln!(
                "starlist: collectors push to http://{}/hub/v1/push",
                mcp.http
            );
            serve_http(starlist::http::hub_app(hub, cfg), &mcp).await
        }
        #[cfg(feature = "hub")]
        Cmd::HubToken { service, dir } => {
            let token =
                starlist::hub::Hub::add_token(&dir, &service).map_err(anyhow::Error::msg)?;
            eprintln!(
                "starlist: push token for '{service}' (saved hashed in {}; shown only now):",
                dir.display()
            );
            println!("{token}");
            Ok(())
        }
        #[cfg(not(feature = "hub"))]
        Cmd::Hub { .. } | Cmd::HubToken { .. } => {
            bail!("this starlist was built without the `hub` feature")
        }
        Cmd::Export { since, db } => {
            let store = open_store(&db)?;
            let now = starlist::analysis::now();
            let (lo, _) = starlist::analysis::resolve_time(&store, &since, now)
                .map_err(anyhow::Error::msg)?;
            let stdout = std::io::stdout();
            let mut out = std::io::BufWriter::new(stdout.lock());
            let n = starlist::export::write(&store, lo, &mut out).map_err(anyhow::Error::msg)?;
            eprintln!("starlist: exported {n} lines");
            Ok(())
        }
        Cmd::Mark {
            name,
            note,
            at,
            deploy,
            db,
        } => {
            let store = open_store(&db)?;
            let v = starlist::analysis::add_marker(
                &store,
                &name,
                note.as_deref(),
                at.as_deref(),
                deploy,
                starlist::analysis::now(),
            )
            .map_err(anyhow::Error::msg)?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
    }
}
