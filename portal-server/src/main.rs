//! Account Portal server: one binary serving the Management API and the Sync API.

mod crypt;
mod db;
mod http;
mod limiter;
mod passkey;
mod push;
mod store;
#[cfg(test)]
mod tests;

use std::io::{BufRead, IsTerminal};
use std::net::SocketAddr;

use anyhow::{bail, Context, Result};
use portal_core::authz::Actor;
use portal_core::entity::TeamId;
use portal_core::service::{AuthService, TokenService};

const USAGE: &str = "usage:
  portal-server [serve]         run the server
  portal-server admin <login>   create a system admin, or reset its password;
                                the password is read from PORTAL_ADMIN_PASSWORD or from stdin
  portal-server token <team id> <name>
                                issue a machine token for that team and print it, for a machine
                                set up from this host (e.g. `portal-agent jobs` on the portal itself)

environment:
  PORTAL_DB                 database file (default portal.db)
  PORTAL_LISTEN             address to listen on (default 127.0.0.1:8080)
  PORTAL_TRUST_PROXY=1      behind a reverse proxy: take client addresses from X-Forwarded-For
                            (the right-most entry; only the proxy may reach PORTAL_LISTEN)
  PORTAL_TRUSTED_NETWORKS   networks that may sign in, e.g. 10.0.0.0/8,192.168.0.0/16; anywhere
                            else gets only the registration form (default: every address)
  PORTAL_DOWNLOADS          directory with portal-agent, portal_nfs.tar.gz and ca.pem for node installs
                            (default /usr/local/share/account-portal)
  PORTAL_PUBLIC_URL         where a browser notification leads, e.g. https://portal.example.edu
                            (default: wherever the page was when the browser was allowed)
  PORTAL_PASSKEY_ORIGINS    where the portal is opened, for passkeys, e.g.
                            https://portal.example.edu,https://portal-in.example.edu (default: no passkeys)
  PORTAL_PASSKEY_RP_ID      the domain passkeys are bound to (default: the longest one all of those are under)
  PORTAL_INSECURE_COOKIES=1 session cookie without Secure, for plain-HTTP testing only";

fn flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn app(db_path: &str) -> Result<http::AppRef> {
    let trusted = http::Networks::parse(&std::env::var("PORTAL_TRUSTED_NETWORKS").unwrap_or_default())
        .map_err(|e| anyhow::anyhow!("PORTAL_TRUSTED_NETWORKS: {e}"))?;
    let origins: Vec<String> = std::env::var("PORTAL_PASSKEY_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .map(|o| o.trim().to_string())
        .filter(|o| !o.is_empty())
        .collect();
    let passkeys = if origins.is_empty() {
        None
    } else {
        let rp_id = std::env::var("PORTAL_PASSKEY_RP_ID").ok();
        Some(
            portal_core::webauthn::Site::new(&origins, rp_id.as_deref())
                .map_err(|e| anyhow::anyhow!("PORTAL_PASSKEY_ORIGINS: {e}"))?,
        )
    };
    // Opens the file, applies pragmas and pending migrations.
    let db = db::Db::open(db_path)?;
    Ok(http::App::new(
        db,
        http::Settings {
            secure_cookies: !flag("PORTAL_INSECURE_COOKIES"),
            trust_proxy: flag("PORTAL_TRUST_PROXY"),
            trusted,
            public_url: std::env::var("PORTAL_PUBLIC_URL")
                .ok()
                .map(|u| u.trim().trim_end_matches('/').to_string())
                .filter(|u| !u.is_empty()),
            passkeys,
        },
    ))
}

/// Work item OPS-02: the first system admin cannot be made through an API nobody may call yet.
fn admin(db_path: &str, login: &str) -> Result<()> {
    let password = match std::env::var("PORTAL_ADMIN_PASSWORD") {
        Ok(p) => p,
        Err(_) => {
            if std::io::stdin().is_terminal() {
                eprintln!("password for {login} (it will be visible; set PORTAL_ADMIN_PASSWORD to avoid typing it):");
            }
            let mut line = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut line)
                .context("read the password")?;
            line.trim_end_matches(['\r', '\n']).to_string()
        }
    };
    let app = app(db_path)?;
    let login = login.to_string();
    let shown = login.clone();
    app.db
        .write(|store| AuthService::bootstrap_admin(&mut app.cx(store), &login, &password))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    eprintln!("{shown} is a system admin");
    Ok(())
}

/// A machine token without going through the web page: whoever can run this on the portal's
/// host can read the database anyway. Printed once, like the page does; the audit log shows
/// it as issued by nobody's account.
fn token(db_path: &str, team: &str, name: &str) -> Result<()> {
    let team = TeamId(
        team.parse()
            .context("the team id is a number: see the team's page address")?,
    );
    let app = app(db_path)?;
    let system = Actor {
        is_system_admin: true,
        ..Default::default()
    };
    let name = name.to_string();
    let issued = app
        .db
        .write(|store| TokenService::issue(&mut app.cx(store), &system, team, &name, None))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("{}", issued.plaintext);
    Ok(())
}

async fn serve(db_path: &str) -> Result<()> {
    let listen = std::env::var("PORTAL_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let app = app(db_path)?;
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("listen on {listen}"))?;
    eprintln!("portal-server listening on http://{listen} (db: {db_path})");
    if let Some(nets) = &app.settings.trusted {
        eprintln!("portal-server: signing in from {nets} and this host only; elsewhere only the registration form");
        // Anyone who reaches the port directly could name any address in X-Forwarded-For.
        let local = listen.parse::<SocketAddr>().is_ok_and(|a| a.ip().is_loopback());
        if app.settings.trust_proxy && !local {
            eprintln!("portal-server: warning: PORTAL_TRUST_PROXY with {listen} reachable from other hosts: a client can pretend to be inside");
        }
    }
    tokio::spawn(reminders(app.clone()));
    tokio::spawn(push::run(app.clone()));
    let service = http::router(app).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service).await?;
    Ok(())
}

/// Once a minute: GPU requests about to end or ended, identities about to end (DESIGN §2.11,
/// §11.4). A failed round is logged and tried again the next minute.
async fn reminders(app: http::AppRef) {
    let mut every = tokio::time::interval(std::time::Duration::from_secs(60));
    loop {
        every.tick().await;
        let done = app
            .write(|cx| {
                portal_core::service::GpuService::tick(cx)?;
                portal_core::service::IdentityService::tick(cx)
            })
            .await;
        if let Err(e) = done {
            eprintln!("portal-server: reminders: {}", e.0);
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let db_path = std::env::var("PORTAL_DB").unwrap_or_else(|_| "portal.db".into());
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] | ["serve"] => serve(&db_path).await,
        ["admin", login] => admin(&db_path, login),
        ["token", team, name] => token(&db_path, team, name),
        _ => bail!("{USAGE}"),
    }
}
