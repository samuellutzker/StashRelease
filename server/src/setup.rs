use axum::{
    extract::State,
    http::StatusCode,
    response::Html,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::{Mutex, Notify};
use tracing::info;

use crate::config::{hash_password_with_scram, Config, TlsConfig};

struct SetupState {
    config_path: String,
    done: Notify,
    saved_info: Mutex<Option<ConnInfo>>,
}

struct ConnInfo {
    port: u16,
    tls: bool,
}

#[derive(Deserialize)]
struct SetupRequest {
    password: String,
    port: u16,
    data_dir: String,
    max_file_size_mb: u64,
    tls: bool,
}

/// Noop if a valid config with a password hash already exists.
/// Otherwise starts a local HTTP server, opens the user's browser,
/// and blocks until the user clicks "Start Server" on the /ready page.
pub async fn run_if_needed(config_path: &str) {
    if needs_setup(config_path) {
        run_wizard(config_path).await;
    }
}

fn needs_setup(config_path: &str) -> bool {
    if !std::path::Path::new(config_path).exists() {
        return true;
    }
    Config::load(config_path).map_or(true, |cfg| cfg.password_hash.is_none())
}

async fn run_wizard(config_path: &str) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("setup wizard: cannot bind");
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}");

    info!("First run — complete setup at {url}");
    open_browser(&url);

    let state = Arc::new(SetupState {
        config_path: config_path.to_string(),
        done: Notify::new(),
        saved_info: Mutex::new(None),
    });

    let app = Router::new()
        .route("/", get(get_setup_page))
        .route("/setup", post(post_setup))
        .route("/ready", get(get_ready_page))
        .route("/done", post(post_done))
        .with_state(Arc::clone(&state))
        .layer(axum::middleware::map_response(
            |mut resp: axum::response::Response| async move {
                crate::web::apply_security_headers("/", false, resp.headers_mut());
                resp
            },
        ));

    let shutdown_state = Arc::clone(&state);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { shutdown_state.done.notified().await })
        .await
        .expect("setup wizard: server error");

    info!("Setup complete — starting server…");
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", url])
            .spawn();
    }
}

async fn get_setup_page() -> Html<String> {
    Html(SETUP_HTML.replace("__STYLE__", SETUP_STYLE))
}

async fn post_setup(
    State(state): State<Arc<SetupState>>,
    Json(req): Json<SetupRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if let Some(problem) = crate::config::password_problem(&req.password) {
        return Err((StatusCode::BAD_REQUEST, problem));
    }
    if req.port == 0 {
        return Err((StatusCode::BAD_REQUEST, "Invalid port number.".into()));
    }

    let data_dir = req.data_dir.trim().to_string();
    let data_dir = if data_dir.is_empty() {
        "./data".to_string()
    } else {
        data_dir
    };

    let (password_hash, password_scram) = hash_password_with_scram(&req.password);
    let cfg = Config {
        bind: Some(format!("0.0.0.0:{}", req.port)),
        password_hash: Some(password_hash),
        password_scram: Some(password_scram),
        allow_legacy_auth: None,
        tombstone_retention_days: None,
        data_dir: Some(data_dir),
        max_file_size_mb: Some(req.max_file_size_mb.max(1)),
        web_bind: None,
        web_tls: None,
        web_cert_path: None,
        web_key_path: None,
        share_token_hash: None,
        session_epoch: None,
        mirror: None,
        tls: if req.tls {
            Some(TlsConfig {
                enabled: true,
                cert_path: None,
                key_path: None,
            })
        } else {
            None
        },
    };

    Config::save(&state.config_path, &cfg)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    *state.saved_info.lock().await = Some(ConnInfo {
        port: req.port,
        tls: req.tls,
    });

    Ok(Json(serde_json::json!({"ok": true})))
}

async fn get_ready_page(State(state): State<Arc<SetupState>>) -> Html<String> {
    let (port, tls) = {
        let guard = state.saved_info.lock().await;
        let Some(info) = &*guard else {
            return Html(format!(
                "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"UTF-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\"><title>Stash — Setup</title><style>{SETUP_STYLE}</style></head><body><div class=\"card center\"><h1>Setup isn't finished yet</h1><p class=\"sub\" style=\"margin-top:8px\">Complete the first step to continue.</p><a class=\"btn\" style=\"display:inline-block;width:auto;text-decoration:none\" href=\"/\">Back to setup</a></div></body></html>"
            ));
        };
        (info.port, info.tls)
    };

    let lan_ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    let mut url = format!("stash://{}:{}", lan_ip, port);
    if tls {
        url.push_str("?tls=1");
    }
    let qr = qr_svg_inline(&url);

    let html = READY_HTML_TEMPLATE
        .replace("__STYLE__", SETUP_STYLE)
        .replace("__QR_SVG__", &qr)
        .replace("__URL__", &url)
        .replace("__PORT__", &port.to_string())
        .replace("__TLS__", if tls { "Yes" } else { "No" });
    Html(html)
}

async fn post_done(State(state): State<Arc<SetupState>>) -> Json<serde_json::Value> {
    state.done.notify_one();
    Json(serde_json::json!({"ok": true}))
}

/// Detect the primary LAN IP by connecting a UDP socket (no packet sent).
pub(crate) fn detect_lan_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

/// Render a QR code as an inline SVG (XML declaration stripped).
pub(crate) fn qr_svg_inline(data: &str) -> String {
    use qrcode::{render::svg, QrCode};
    let code = QrCode::new(data).unwrap_or_else(|_| QrCode::new(b"?").unwrap());
    let svg = code.render::<svg::Color>().min_dimensions(200, 200).build();
    match svg.find("<svg") {
        Some(i) => svg[i..].to_string(),
        None => svg,
    }
}

/// Shared stylesheet of the setup pages — the Android app's look, like the web UI's login.
const SETUP_STYLE: &str = r#"*{margin:0;padding:0;box-sizing:border-box}
:root{--primary:#1A237E;--bg:#F3F4F8;--surface:#FFFFFF;--text:#1A1A2E;--dim:#6B6F88;--divider:#E8EAED;--selected:#E8EAF6;--danger:#D32F2F;--ok:#2E7D32;color-scheme:light}
body{font-family:Roboto,-apple-system,BlinkMacSystemFont,'Segoe UI',system-ui,sans-serif;color:var(--text);min-height:100vh;display:flex;align-items:center;justify-content:center;padding:16px;background:linear-gradient(180deg,var(--primary) 0,var(--primary) 38vh,var(--bg) 38vh)}
.card{background:var(--surface);border-radius:18px;padding:32px 28px;width:100%;max-width:460px;box-shadow:0 4px 14px rgba(26,35,126,.16)}
.brand{display:flex;align-items:center;gap:12px;margin-bottom:6px}
.brand svg{border-radius:50%;flex-shrink:0}
h1{font-size:24px;font-weight:700}
.sub{color:var(--dim);font-size:14px;margin-bottom:24px;line-height:1.5}
.field{margin-bottom:16px}
label{display:block;font-size:13px;color:var(--dim);margin-bottom:6px}
input[type=password],input[type=text],input[type=number]{width:100%;padding:12px 14px;background:var(--surface);border:1px solid #C5CAE0;border-radius:10px;color:var(--text);font-size:15px;font-family:inherit;outline:none;transition:border-color .15s,box-shadow .15s}
input:focus{border-color:var(--primary);box-shadow:0 0 0 3px rgba(26,35,126,.12)}
.row{display:flex;gap:12px}
.row .field{flex:1;min-width:0}
.check-row{display:flex;align-items:flex-start;gap:10px;font-size:14px;color:var(--text);cursor:pointer;padding:6px 0;margin-bottom:10px;line-height:1.4}
.check-row input[type=checkbox]{width:18px;height:18px;accent-color:var(--primary);cursor:pointer;flex-shrink:0;margin-top:1px}
.check-row small{display:block;color:var(--dim);font-size:12px}
.btn{width:100%;padding:13px 28px;background:var(--primary);color:#fff;border:none;border-radius:26px;font-size:15px;font-weight:500;letter-spacing:.02em;cursor:pointer;margin-top:6px;transition:background .15s;box-shadow:0 1px 3px rgba(26,35,126,.2)}
.btn:hover{background:#283593}
.btn:disabled{opacity:.6;cursor:default}
.err{color:var(--danger);font-size:13px;margin-top:10px;min-height:18px}
.center{text-align:center}
.center .brand{justify-content:center}
.medal{width:72px;height:72px;border-radius:50%;background:var(--selected);box-shadow:0 0 0 6px #fff,0 0 0 7px var(--divider);display:flex;align-items:center;justify-content:center;margin:4px auto 18px}
.qr-wrap{background:#fff;border:1px solid var(--divider);border-radius:14px;padding:12px;display:inline-block;margin:0 auto 16px}
.qr-wrap svg{display:block;width:200px;height:200px}
.url-box{background:var(--bg);border:1px solid var(--divider);border-radius:10px;padding:10px 14px;font-size:12px;word-break:break-all;margin-bottom:16px;color:var(--dim);text-align:left;font-family:ui-monospace,monospace}
.info{font-size:14px;color:var(--dim);margin-bottom:22px;line-height:1.7}
.info strong{color:var(--text)}
.done{display:none;color:var(--ok);font-size:14px;margin-top:14px}
@media(max-width:420px){.row{flex-direction:column;gap:0}.card{padding:26px 20px}}"#;

const SETUP_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<meta name="theme-color" content="#1A237E">
<title>Stash — Setup</title>
<link rel="icon" href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 108 108'><defs><linearGradient id='g' x1='0' y1='26' x2='0' y2='67' gradientUnits='userSpaceOnUse'><stop offset='0' stop-color='%23FFC246'/><stop offset='1' stop-color='%23FF8F00'/></linearGradient></defs><rect width='108' height='108' rx='16' fill='%231A237E'/><path fill='url(%23g)' d='M47,26 L61,26 L61,46 L69,46 L54,67 L39,46 L47,46 Z'/><path fill='none' stroke='%23FFFFFF' stroke-width='6' stroke-linecap='round' stroke-linejoin='round' d='M38,69 L44,81 L64,81 L70,69'/></svg>">
<style>__STYLE__</style>
</head>
<body>
<div class="card">
  <div class="brand"><svg width="44" height="44" viewBox="0 0 108 108" xmlns="http://www.w3.org/2000/svg" aria-hidden="true"><defs><linearGradient id="gS" x1="0" y1="26" x2="0" y2="67" gradientUnits="userSpaceOnUse"><stop offset="0" stop-color="#FFC246"/><stop offset="1" stop-color="#FF8F00"/></linearGradient></defs><rect width="108" height="108" fill="#1A237E"/><path fill="url(#gS)" d="M47,26 L61,26 L61,46 L69,46 L54,67 L39,46 L47,46 Z"/><path fill="none" stroke="#FFFFFF" stroke-width="6" stroke-linecap="round" stroke-linejoin="round" d="M38,69 L44,81 L64,81 L70,69"/></svg><h1>Set up Stash</h1></div>
  <p class="sub">First-run setup of your Stash server. Settings are saved to stash-server.toml next to the server.</p>

  <div class="field"><label>Password</label>
    <input type="password" id="pw" placeholder="At least 12 characters" autocomplete="new-password" autofocus></div>
  <div class="field"><label>Confirm password</label>
    <input type="password" id="pw2" placeholder="Repeat password"></div>

  <div class="row">
    <div class="field"><label>Sync port</label>
      <input type="number" id="port" value="9876" min="1" max="65535"></div>
    <div class="field"><label>Max file size (MB)</label>
      <input type="number" id="maxmb" value="2048" min="1"></div>
  </div>

  <div class="field"><label>Data directory</label>
    <input type="text" id="datadir" value="./data"></div>

  <label class="check-row">
    <input type="checkbox" id="tls" checked>
    <span>Enable TLS<small>Encrypts sync with a self-signed certificate — required for the iOS and Android apps.</small></span>
  </label>

  <button class="btn" id="btn" onclick="go()">Continue →</button>
  <div class="err" id="err"></div>
</div>
<script>
async function go() {
  const pw  = document.getElementById('pw').value;
  const pw2 = document.getElementById('pw2').value;
  const err = document.getElementById('err');
  err.textContent = '';
  if (!pw)           { err.textContent = 'Password is required.'; return; }
  if ([...pw].length < 12) { err.textContent = 'Password must be at least 12 characters (a few random words work well).'; return; }
  if (pw !== pw2)    { err.textContent = 'Passwords do not match.'; return; }
  const port = parseInt(document.getElementById('port').value);
  if (!port || port < 1 || port > 65535) { err.textContent = 'Invalid port.'; return; }
  const btn = document.getElementById('btn');
  btn.disabled = true; btn.textContent = 'Saving…';
  try {
    const r = await fetch('/setup', {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify({
        password: pw, port,
        data_dir: document.getElementById('datadir').value.trim() || './data',
        max_file_size_mb: parseInt(document.getElementById('maxmb').value) || 2048,
        tls: document.getElementById('tls').checked,
      })
    });
    if (r.ok) {
      window.location.href = '/ready';
    } else {
      err.textContent = await r.text();
      btn.disabled = false; btn.textContent = 'Continue →';
    }
  } catch(e) {
    err.textContent = 'Request failed: ' + e.message;
    btn.disabled = false; btn.textContent = 'Continue →';
  }
}
</script>
</body>
</html>"##;

const READY_HTML_TEMPLATE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<meta name="theme-color" content="#1A237E">
<title>Stash — Ready</title>
<link rel="icon" href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 108 108'><defs><linearGradient id='g' x1='0' y1='26' x2='0' y2='67' gradientUnits='userSpaceOnUse'><stop offset='0' stop-color='%23FFC246'/><stop offset='1' stop-color='%23FF8F00'/></linearGradient></defs><rect width='108' height='108' rx='16' fill='%231A237E'/><path fill='url(%23g)' d='M47,26 L61,26 L61,46 L69,46 L54,67 L39,46 L47,46 Z'/><path fill='none' stroke='%23FFFFFF' stroke-width='6' stroke-linecap='round' stroke-linejoin='round' d='M38,69 L44,81 L64,81 L70,69'/></svg>">
<style>__STYLE__</style>
</head>
<body>
<div class="card center">
  <div class="medal"><svg width="34" height="34" viewBox="0 0 24 24" fill="none" stroke="#1A237E" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M5,12.5 L10,17.5 L19,7"/></svg></div>
  <h1>Setup complete</h1>
  <p class="sub">Scan the QR code with the Stash app to connect it automatically, then start the server.</p>

  <div class="qr-wrap">__QR_SVG__</div>

  <div class="url-box">__URL__</div>

  <p class="info">
    Port: <strong>__PORT__</strong> &nbsp;·&nbsp; TLS: <strong>__TLS__</strong><br>
    In the Stash app: Settings → Scan QR
  </p>

  <button class="btn" id="startBtn" onclick="startServer()">Start server</button>
  <div class="done" id="doneMsg">✓ The server is starting — you can close this tab.</div>
</div>
<script>
async function startServer() {
  const btn = document.getElementById('startBtn');
  btn.disabled = true; btn.textContent = 'Starting…';
  try {
    await fetch('/done', {method:'POST'});
    btn.style.display = 'none';
    document.getElementById('doneMsg').style.display = 'block';
  } catch(e) {
    btn.disabled = false; btn.textContent = 'Start server';
  }
}
</script>
</body>
</html>"##;
