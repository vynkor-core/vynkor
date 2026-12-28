use clap::Subcommand;

#[derive(Subcommand)]
pub enum PluginCmd {
    /// List plugins from the store, or the installed ones.
    List {
        #[arg(long)]
        refresh: bool,
        /// Only what is installed here; works offline.
        #[arg(long)]
        installed: bool,
    },
    /// Search the store.
    Search {
        query: String,
        #[arg(long)]
        refresh: bool,
    },
    /// Start a plugin.
    Start { id: String },
    /// Stop a plugin.
    Stop { id: String },
    /// Stop a plugin and start it again.
    Restart { id: String },
    /// Show what a plugin printed last.
    Logs {
        id: String,
        #[arg(long, default_value = "20")]
        lines: usize,
    },
    /// Install a plugin (runs `vynm install`).
    Install {
        target: String,
        #[arg(long)]
        refresh: bool,
    },
    /// Remove a plugin (runs `vynm remove`).
    Remove { target: String },
    /// Keep a plugin installed, but do not start it with the kernel.
    ///
    /// Renames `plugins.d/<slug>.yaml` to `<slug>.yaml.disabled`.
    Disable { id: String },
    /// Undo `disable`.
    Enable { id: String },
}

/// `port`/`tls`: derive the kernel API's base URL (scheme + host + port).
/// `token`: presented as `Authorization: Bearer <token>` on every request —
/// required against a secured kernel (R5-06, AUDIT H-02/H-03).
///
/// V-07 (D4): start/stop/restart/logs stay pure REST calls; the marketplace
/// commands delegate to vynm — the grammar above is kept so existing scripts
/// and muscle memory keep working while the implementation lives in
/// vynkor-manager. Shim removal deferred to stage 3.
pub async fn handle(
    cmd: PluginCmd,
    port: u16,
    token: Option<&str>,
    tls: bool,
    cert_path: Option<&std::path::Path>,
    config_path: &str,
) -> anyhow::Result<()> {
    let base = base_url(port, tls);
    let client = build_client(tls, cert_path)?;

    match cmd {
        PluginCmd::Start { id } => {
            api_post(&client, &base, &format!("/plugins/{id}/start"), token).await?;
            println!("Plugin '{id}' started.");
        }
        PluginCmd::Stop { id } => {
            api_post(&client, &base, &format!("/plugins/{id}/stop"), token).await?;
            println!("Plugin '{id}' stopped.");
        }
        PluginCmd::Restart { id } => {
            api_post(&client, &base, &format!("/plugins/{id}/restart"), token).await?;
            println!("Plugin '{id}' restarted.");
        }
        PluginCmd::Logs { id, lines } => {
            let body = api_get(
                &client,
                &base,
                &format!("/plugins/{id}/logs?lines={lines}"),
                token,
            )
            .await?;
            print_log_lines(&body);
        }
        // ── D4 delegation shims ─────────────────────────────────────────
        // --config is forwarded so vynm resolves the same plugins.d the
        // kernel boots from. Accepted-but-ignored flags (--refresh,
        // --installed) keep the grammar stable.
        PluginCmd::List { .. } => {
            exec_vynm(&["list".into(), "--config".into(), config_path.into()])?
        }
        PluginCmd::Search { query, .. } => exec_vynm(&[
            "search".into(),
            query,
            "--config".into(),
            config_path.into(),
        ])?,
        PluginCmd::Install { target, .. } => exec_vynm(&[
            "install".into(),
            target,
            "--config".into(),
            config_path.into(),
        ])?,
        PluginCmd::Remove { target } => exec_vynm(&[
            "remove".into(),
            target,
            "--config".into(),
            config_path.into(),
        ])?,
        PluginCmd::Disable { id } => {
            exec_vynm(&["disable".into(), id, "--config".into(), config_path.into()])?
        }
        PluginCmd::Enable { id } => {
            exec_vynm(&["enable".into(), id, "--config".into(), config_path.into()])?
        }
    }
    Ok(())
}

/// `vyn status` plugin table from the kernel's `GET /plugins`.
/// The kernel's `/plugins` list.
pub async fn list_plugins(
    port: u16,
    tls: bool,
    cert_path: Option<&std::path::Path>,
    token: Option<&str>,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let client = build_client(tls, cert_path)?;
    let body = api_get(&client, &base_url(port, tls), "/plugins", token).await?;
    Ok(serde_json::from_str(&body)?)
}

/// `vyn status` table; `health` (plugin id → cell) adds a HEALTH column
/// when not empty.
pub fn status_table(
    plugins: &[serde_json::Value],
    health: &std::collections::HashMap<String, String>,
) -> String {
    render_status_table(plugins, now_secs(), health)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn human_age(s: u64) -> String {
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h{}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{}h", s / 86_400, s % 86_400 / 3600),
    }
}

/// One row per plugin, problems first (declared but not connected, except
/// lazy ones, or unhealthy), then by id; a summary line at the end.
/// `registered_at` and `now` are unix seconds. A non-empty `health` adds a
/// HEALTH column (FND-08).
pub fn render_status_table(
    plugins: &[serde_json::Value],
    now: u64,
    health: &std::collections::HashMap<String, String>,
) -> String {
    let mut rows: Vec<(bool, String, String, String, String, String)> = plugins
        .iter()
        .map(|p| {
            let id = p["plugin_id"].as_str().unwrap_or("?").to_string();
            let state = p["state"].as_str().unwrap_or("?").to_string();
            let device = p["device_id"].as_str().unwrap_or("local").to_string();
            let since = match p["registered_at"].as_u64() {
                Some(t) if t > 0 && t <= now => human_age(now - t),
                _ => "-".to_string(),
            };
            // "registered" = connected, the rest = declared only
            let ok = matches!(state.as_str(), "registered" | "lazy")
                && health.get(&id).is_none_or(|h| h == "ok" || h == "-");
            // why it failed, or crashed before the restart under way
            let why = p["failure"]["message"].as_str().unwrap_or("").to_string();
            (ok, id, state, device, since, why)
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let w = rows.iter().map(|r| r.1.len()).max().unwrap_or(6).max(6);
    let with_health = !health.is_empty();
    let mut out = format!(
        "{:<w$}  {:<10} {:<10} {:<8}",
        "PLUGIN", "STATE", "DEVICE", "UP"
    );
    if with_health {
        out.push_str(" HEALTH");
    }
    let mut out = out.trim_end().to_string();
    out.push('\n');
    for (ok, id, state, device, since, why) in &rows {
        let mark = match (*ok, why.is_empty()) {
            (true, _) => String::new(),
            (false, true) => " !".to_string(),
            (false, false) => format!(" ! {why}"),
        };
        let line = if with_health {
            let h = health.get(id).map(String::as_str).unwrap_or("");
            format!("{id:<w$}  {state:<10} {device:<10} {since:<8} {h}{mark}")
        } else {
            format!("{id:<w$}  {state:<10} {device:<10} {since}{mark}")
        };
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.push_str(&format!(
        "{} plugin(s), {} running, {} not running",
        rows.len(),
        rows.iter().filter(|r| r.2 == "registered").count(),
        rows.iter()
            .filter(|r| !matches!(r.2.as_str(), "registered" | "lazy"))
            .count()
    ));
    if with_health {
        let bad = rows.iter().filter(|r| r.2 == "registered" && !r.0).count();
        out.push_str(&format!(", {bad} unhealthy"));
    }
    out.push('\n');
    for p in plugins {
        let calls: Vec<&str> = p["undeclared_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect();
        if !calls.is_empty() {
            out.push_str(&format!(
                "note: {} calls {} without naming it in `requires` or `uses` of its plugin.json\n",
                p["plugin_id"].as_str().unwrap_or("?"),
                calls.join(", ")
            ));
        }
    }
    out
}

/// The logs endpoint returns a JSON array of strings; print one per line.
/// Unparsable bodies print verbatim — never swallowed as empty output.
fn print_log_lines(body: &str) {
    print!("{}", render_log_lines(body));
}

fn render_log_lines(body: &str) -> String {
    match serde_json::from_str::<Vec<String>>(body) {
        Ok(lines) => lines.iter().map(|l| format!("{l}\n")).collect(),
        Err(_) => body.to_string(),
    }
}

/// D4 shim: announce the move, then hand off. A missing binary degrades to an
/// actionable message instead of a bare ENOENT — zero silent breakage.
fn exec_vynm(args: &[String]) -> anyhow::Result<()> {
    println!(
        "note: 'vyn plugin …' moved to vynm — running: vynm {}",
        args.join(" ")
    );
    match std::process::Command::new("vynm").args(args).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => anyhow::bail!("vynm exited with {status}"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
            "'marketplace' commands moved to vynm — install it first \
             (cargo install vynkor-manager), or run manually: vynm {}",
            args.join(" ")
        ),
        Err(e) => Err(e.into()),
    }
}

/// The kernel API's base URL. TLS is on whenever the kernel config declares
/// `tls_cert_path`/`tls_key_path` (see `ApiServer::run`) — never guessed from
/// the port.
fn base_url(port: u16, tls: bool) -> String {
    let scheme = if tls { "https" } else { "http" };
    format!("{scheme}://127.0.0.1:{port}")
}

/// HTTP client for the kernel API. TLS (D-07, on by default) pins the exact
/// certificate the kernel serves — the operator-provided one or the
/// auto-generated self-signed pair — instead of silently accepting anything.
pub(crate) fn build_client(
    tls: bool,
    cert_path: Option<&std::path::Path>,
) -> anyhow::Result<reqwest::Client> {
    if !tls {
        return Ok(reqwest::Client::new());
    }
    let cert_path = cert_path.ok_or_else(|| {
        anyhow::anyhow!("tls enabled but no certificate path known for this config")
    })?;
    let pem = std::fs::read(cert_path).map_err(|_| {
        anyhow::anyhow!(
            "cannot read TLS certificate at {} — start the kernel once so it generates one",
            cert_path.display()
        )
    })?;
    let cert = reqwest::Certificate::from_pem(&pem)?;
    Ok(reqwest::Client::builder()
        .add_root_certificate(cert)
        .build()?)
}

pub(crate) async fn api_get(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    token: Option<&str>,
) -> anyhow::Result<String> {
    let url = format!("{base}{path}");
    let mut req = client.get(&url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("kernel not running — start it with `vyn start`"))?;
    if !resp.status().is_success() {
        anyhow::bail!("API error: HTTP {}", resp.status());
    }
    Ok(resp.text().await?)
}

pub(crate) async fn api_post(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    token: Option<&str>,
) -> anyhow::Result<()> {
    let url = format!("{base}{path}");
    let mut req = client.post(&url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("kernel not running — start it with `vyn start`"))?;
    if !resp.status().is_success() {
        anyhow::bail!("API error: HTTP {}", resp.status());
    }
    Ok(())
}

/// POST a JSON body and return the response body. Non-2xx surfaces the
/// UX-1 envelope's message rather than a bare status.
pub(crate) async fn api_post_json(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    token: Option<&str>,
    body: &serde_json::Value,
) -> anyhow::Result<String> {
    let url = format!("{base}{path}");
    let mut req = client.post(&url).json(body);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("kernel not running — start it with `vyn start`"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        let msg = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v.get("message")?.as_str().map(str::to_string));
        match msg {
            Some(m) => anyhow::bail!("API error: HTTP {status}: {m}"),
            None => anyhow::bail!("API error: HTTP {status}"),
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_defaults_to_http() {
        assert_eq!(base_url(8080, false), "http://127.0.0.1:8080");
    }

    #[test]
    fn render_log_lines_prints_json_array_one_per_line() {
        assert_eq!(
            render_log_lines(r#"["line one","line two"]"#),
            "line one\nline two\n"
        );
    }

    #[test]
    fn render_log_lines_empty_array_is_empty_output() {
        assert_eq!(render_log_lines("[]"), "");
    }

    #[test]
    fn render_log_lines_falls_back_on_unparsable_body() {
        assert_eq!(render_log_lines("not json"), "not json");
    }

    #[test]
    fn base_url_uses_https_when_tls_configured() {
        assert_eq!(base_url(8443, true), "https://127.0.0.1:8443");
    }

    #[tokio::test]
    async fn api_get_attaches_bearer_token_when_present() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/plugins/x/logs")
            .match_header("authorization", "Bearer tok-123")
            .with_status(200)
            .with_body("log line")
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let body = api_get(&client, &server.url(), "/plugins/x/logs", Some("tok-123"))
            .await
            .unwrap();
        assert_eq!(body, "log line");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn api_get_sends_no_authorization_header_without_token() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/plugins/x/logs")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_body("log line")
            .create_async()
            .await;

        let client = reqwest::Client::new();
        api_get(&client, &server.url(), "/plugins/x/logs", None)
            .await
            .unwrap();
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn api_post_attaches_bearer_token_when_present() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/plugins/x/start")
            .match_header("authorization", "Bearer tok-456")
            .with_status(200)
            .create_async()
            .await;

        let client = reqwest::Client::new();
        api_post(&client, &server.url(), "/plugins/x/start", Some("tok-456"))
            .await
            .unwrap();
        mock.assert_async().await;
    }

    #[test]
    fn build_client_without_tls_is_plain() {
        assert!(build_client(false, None).is_ok());
    }

    #[test]
    fn build_client_tls_requires_a_cert_path() {
        assert!(build_client(true, None).is_err());
    }

    #[test]
    fn status_table_health_column() {
        let plugins = serde_json::json!([
            {"plugin_id": "notes", "state": "registered", "registered_at": 1_000, "device_id": "local"},
            {"plugin_id": "mic", "state": "registered", "registered_at": 1_000, "device_id": "local"},
            {"plugin_id": "clipboard", "state": "registered", "registered_at": 1_000, "device_id": "local"},
            {"plugin_id": "stt", "state": "lazy", "registered_at": 0, "device_id": "local"}
        ]);
        let health: std::collections::HashMap<String, String> = [
            ("notes", "ok"),
            ("mic", "degraded: no device"),
            ("clipboard", "-"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        let t = render_status_table(plugins.as_array().unwrap(), 1_000 + 60, &health);
        let lines: Vec<&str> = t.lines().collect();
        assert!(lines[0].ends_with("HEALTH"), "{t}");
        assert!(
            lines[1].starts_with("mic") && lines[1].ends_with("degraded: no device !"),
            "{t}"
        );
        assert!(
            lines[2].starts_with("clipboard") && lines[2].ends_with(" -"),
            "{t}"
        );
        assert!(
            lines[3].starts_with("notes") && lines[3].ends_with(" ok"),
            "{t}"
        );
        assert!(
            lines[4].starts_with("stt") && lines[4].contains("lazy"),
            "{t}"
        );
        assert_eq!(
            lines[5],
            "4 plugin(s), 3 running, 0 not running, 1 unhealthy"
        );
    }

    #[test]
    fn status_table_puts_problems_first() {
        let plugins = serde_json::json!([
            {"plugin_id": "notes", "state": "registered", "registered_at": 1_000, "device_id": "local"},
            {"plugin_id": "agent", "state": "stopped", "registered_at": 0, "device_id": "local"},
            {"plugin_id": "ai", "state": "registered", "registered_at": 1_000 + 3_600 - 61, "device_id": "local"},
            {"plugin_id": "stt", "state": "lazy", "registered_at": 0, "device_id": "local"}
        ]);
        let t = render_status_table(
            plugins.as_array().unwrap(),
            1_000 + 3_600,
            &Default::default(),
        );
        let lines: Vec<&str> = t.lines().collect();
        assert!(lines[0].starts_with("PLUGIN"));
        assert!(
            lines[1].starts_with("agent") && lines[1].ends_with("- !"),
            "{t}"
        );
        assert!(
            lines[2].starts_with("ai") && lines[2].ends_with("1m"),
            "{t}"
        );
        assert!(
            lines[3].starts_with("notes") && lines[3].ends_with("1h0m"),
            "{t}"
        );
        assert!(
            lines[4].starts_with("stt") && lines[4].contains("lazy"),
            "{t}"
        );
        assert_eq!(lines[5], "4 plugin(s), 2 running, 1 not running");
    }

    #[test]
    fn status_table_says_why_a_plugin_failed() {
        let plugins = serde_json::json!([
            {"plugin_id": "agent", "state": "failed", "registered_at": 0, "device_id": "local",
             "failure": {"message": "exited with code 3", "exit_code": 3, "at": 1}}
        ]);
        let t = render_status_table(plugins.as_array().unwrap(), 10, &Default::default());
        let line = t.lines().nth(1).unwrap();
        assert!(line.contains("failed"), "{t}");
        assert!(line.ends_with("! exited with code 3"), "{t}");
    }

    #[test]
    fn status_names_undeclared_calls() {
        let plugins = [
            serde_json::json!({"plugin_id": "notes", "state": "registered",
                "undeclared_calls": ["network", "tts"]}),
            serde_json::json!({"plugin_id": "ai", "state": "registered"}),
        ];
        let out = render_status_table(&plugins, 0, &Default::default());
        assert!(
            out.contains("note: notes calls network, tts without"),
            "{out}"
        );
        assert_eq!(out.matches("note:").count(), 1, "{out}");
    }
}
