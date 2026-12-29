//! The API from the outside: every test drives the router the way a client would, against
//! the real services, the real SQLite schema with its triggers, and libxcrypt.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, ETAG, IF_NONE_MATCH, RETRY_AFTER, SET_COOKIE};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use portal_core::service::AuthService;
use portal_types::nodes::NodesSnapshot;
use portal_types::snapshot::Snapshot;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::db::Db;
use crate::http::{router, App, AppRef, Networks, Settings};

const ROOT_PW: &str = "root-password-1";

struct T {
    app: AppRef,
    router: Router,
    /// Session of the system admin.
    root: String,
}

struct Reply {
    status: StatusCode,
    body: Value,
    /// The body as text, for what is not JSON.
    text: String,
    headers: HeaderMap,
}

impl Reply {
    fn id(&self) -> i64 {
        self.body["id"]
            .as_i64()
            .unwrap_or_else(|| panic!("no id in {}", self.body))
    }
    #[track_caller]
    fn ok(self) -> Self {
        assert!(self.status.is_success(), "{} {}", self.status, self.body);
        self
    }
    #[track_caller]
    fn is(self, status: u16) -> Self {
        assert_eq!(self.status.as_u16(), status, "{}", self.body);
        self
    }
}

impl T {
    async fn new() -> Self {
        Self::with(Db::memory()).await
    }

    async fn with(db: Db) -> Self {
        let settings = Settings {
            secure_cookies: true,
            trust_proxy: false,
            trusted: None,
            public_url: None,
            passkeys: None,
        };
        Self::with_settings(db, settings).await
    }

    async fn with_settings(db: Db, settings: Settings) -> Self {
        let app = App::new(db, settings);
        app.db
            .write(|s| AuthService::bootstrap_admin(&mut app.cx(s), "root", ROOT_PW))
            .unwrap();
        let mut t = Self {
            router: router(app.clone()),
            app,
            root: String::new(),
        };
        t.root = t.login("root", ROOT_PW).await;
        t
    }

    async fn send(&self, mut req: Request<Body>) -> Reply {
        // As served: every request comes from some address, here this host's.
        if req.extensions().get::<ConnectInfo<SocketAddr>>().is_none() {
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        }
        let res = self.router.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        Reply {
            status: parts.status,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            text: String::from_utf8_lossy(&bytes).into_owned(),
            headers: parts.headers,
        }
    }

    async fn call(&self, method: &str, path: &str, token: &str, body: Value) -> Reply {
        let mut req = Request::builder().method(method).uri(path);
        if !token.is_empty() {
            req = req.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            req = req.header(CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        };
        self.send(req.body(body).unwrap()).await
    }

    async fn get(&self, path: &str, token: &str) -> Reply {
        self.call("GET", path, token, Value::Null).await
    }
    /// A machine's conditional GET.
    async fn get_if(&self, path: &str, token: &str, etag: &str) -> Reply {
        let req = Request::builder()
            .method("GET")
            .uri(path)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header("If-None-Match", etag)
            .body(Body::empty())
            .unwrap();
        self.send(req).await
    }
    async fn post(&self, path: &str, token: &str, mut body: Value) -> Reply {
        // A user added by hand needs a student / employee id (DESIGN §2.6). Tests that are not
        // about it get the number the user would get as uid, which is what a lab does.
        let team = path
            .strip_prefix("/api/v1/teams/")
            .and_then(|r| r.strip_suffix("/users"))
            .and_then(|t| t.parse::<i64>().ok());
        if let (Some(team), Some(obj)) = (team, body.as_object_mut()) {
            if !obj.contains_key("student_id") {
                let sid = match obj.get("uid").and_then(Value::as_u64) {
                    Some(uid) => uid,
                    None => self.free_uid(team, token).await,
                };
                obj.insert("student_id".into(), json!(sid.to_string()));
            }
        }
        // A new project is private unless told (v0.42). Tests written before that, and not
        // about it, get the old public_read; `post_as_is` sends the body untouched.
        let project = path.starts_with("/api/v1/teams/") && (path.ends_with("/groups") || path.ends_with("/drafts"));
        if let Some(obj) = body.as_object_mut() {
            // a subgroup takes the visibility of the group above
            let made = if project && !obj.contains_key("parent") {
                Some(obj)
            } else if project {
                None
            } else {
                obj.get_mut("new_group").and_then(Value::as_object_mut)
            };
            if let Some(g) = made {
                g.entry("visibility").or_insert(json!("public_read"));
            }
        }
        self.call("POST", path, token, body).await
    }
    async fn post_as_is(&self, path: &str, token: &str, body: Value) -> Reply {
        self.call("POST", path, token, body).await
    }

    /// The uid the next user of `team` would get: what the server allocates.
    async fn free_uid(&self, team: i64, token: &str) -> u64 {
        let token = if token.is_empty() {
            self.root.clone()
        } else {
            token.to_string()
        };
        let t = self.get(&format!("/api/v1/teams/{team}"), &self.root).await.body;
        let users = self.get(&format!("/api/v1/teams/{team}/users"), &token).await.body;
        let groups = self.get(&format!("/api/v1/teams/{team}/groups"), &self.root).await.body;
        let mut used: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
        for u in users.as_array().into_iter().flatten() {
            used.extend(u["uid"].as_u64());
            used.extend(u["student_id"].as_str().and_then(|s| s.parse::<u64>().ok()));
        }
        for g in groups.as_array().into_iter().flatten() {
            used.extend(g["gid"].as_u64());
        }
        for r in t["uid_ranges"].as_array().into_iter().flatten() {
            let (lo, hi) = (r[0].as_u64().unwrap_or(0), r[1].as_u64().unwrap_or(0));
            if let Some(n) = (lo..=hi).find(|n| !used.contains(n)) {
                return n;
            }
        }
        0
    }
    async fn put(&self, path: &str, token: &str, body: Value) -> Reply {
        self.call("PUT", path, token, body).await
    }
    async fn patch(&self, path: &str, token: &str, body: Value) -> Reply {
        self.call("PATCH", path, token, body).await
    }
    async fn delete(&self, path: &str, token: &str) -> Reply {
        self.call("DELETE", path, token, Value::Null).await
    }
    async fn delete_json(&self, path: &str, token: &str, body: Value) -> Reply {
        self.call("DELETE", path, token, body).await
    }

    async fn login(&self, login: &str, password: &str) -> String {
        let r = self
            .post(
                "/api/v1/auth/login",
                "",
                json!({ "login": login, "password": password }),
            )
            .await
            .ok();
        r.body["token"].as_str().unwrap().to_string()
    }

    /// An org `ntu` with a team `nlplab` (uids 5000–5999, gids 6500–6599). Returns (org, team).
    async fn team(&self) -> (i64, i64) {
        let org = self
            .post("/api/v1/orgs", &self.root, json!({ "name": "ntu" }))
            .await
            .ok()
            .id();
        let team = self
            .post(
                &format!("/api/v1/orgs/{org}/teams"),
                &self.root,
                json!({ "name": "nlplab", "uid_ranges": [[5000, 5999]], "gid_ranges": [[6500, 6599]] }),
            )
            .await
            .ok()
            .id();
        (org, team)
    }

    /// The team's team-everyone (DESIGN §2.4), made with the team: it has everybody of the
    /// team in it and holds new nodes. Returns its id.
    async fn everyone(&self, team: i64) -> i64 {
        self.get(&format!("/api/v1/teams/{team}"), &self.root).await.ok().body["everyone_group"]
            .as_i64()
            .unwrap()
    }

    /// A user with an account of the same name and password `<name>-password`; returns
    /// (user id, session).
    async fn member(&self, team: i64, name: &str) -> (i64, String) {
        let password = format!("{name}-password");
        let id = self
            .post(
                &format!("/api/v1/teams/{team}/users"),
                &self.root,
                json!({ "username": name, "password": password, "new_account": { "login": name } }),
            )
            .await
            .ok()
            .id();
        (id, self.login(name, &password).await)
    }

    /// A storage laid out as in DESIGN §10.1, all of it the group `lab-admin`'s: `Dataset`
    /// (whose default template is `dataset`) with the category `Audio`, and `Code`; anyone
    /// in the team creates below `Audio` and `Code`.
    async fn tree(&self, team: i64) -> Tree {
        let storage = self
            .post(
                &format!("/api/v1/teams/{team}/storages"),
                &self.root,
                json!({ "name": "nas07", "nfs_host": "10.0.0.7", "nfs_path": "/mnt/pool" }),
            )
            .await
            .is(201)
            .id();
        let lab = self
            .post(
                &format!("/api/v1/teams/{team}/groups"),
                &self.root,
                json!({ "name": "lab-admin" }),
            )
            .await
            .ok()
            .id();
        let root = format!("/api/v1/storages/{storage}/volumes");
        let dataset = self
            .volume(&root, &self.root, json!({ "name": "Dataset", "group": lab }))
            .await;
        self.patch(
            &format!("/api/v1/volumes/{dataset}"),
            &self.root,
            json!({ "child_template": "dataset" }),
        )
        .await
        .ok();
        let below = format!("/api/v1/volumes/{dataset}/children");
        let audio = self
            .volume(&below, &self.root, json!({ "name": "Audio", "group": lab }))
            .await;
        let code = self
            .volume(&root, &self.root, json!({ "name": "Code", "group": lab }))
            .await;
        for id in [audio, code] {
            self.patch(
                &format!("/api/v1/volumes/{id}"),
                &self.root,
                json!({ "child_policy": "everyone" }),
            )
            .await
            .ok();
        }
        Tree {
            storage,
            lab,
            dataset,
            audio: format!("/api/v1/volumes/{audio}/children"),
            code: format!("/api/v1/volumes/{code}/children"),
        }
    }

    /// Creates a volume at `at` and returns its id.
    async fn volume(&self, at: &str, token: &str, body: Value) -> i64 {
        self.post(at, token, body).await.is(201).body[0]["id"].as_i64().unwrap()
    }

    /// An account that is nobody's user, with the password `<login>-password`.
    async fn account(&self, login: &str) -> String {
        let password = format!("{login}-password");
        self.post(
            "/api/v1/accounts",
            &self.root,
            json!({ "login": login, "password": password }),
        )
        .await
        .ok();
        self.login(login, &password).await
    }

    /// Plays the machine that runs `portal-agent jobs`: takes every job of the team there
    /// is and says it went well; what it does on the NAS is the agent's to test.
    async fn work(&self, team: i64) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let machine = self
            .machine_token(team, &format!("worker-{}", N.fetch_add(1, Ordering::Relaxed)))
            .await;
        loop {
            let r = self.post("/sync/v1/jobs/claim", &machine, json!({})).await;
            if r.status == StatusCode::NO_CONTENT {
                return;
            }
            let id = r.ok().body["id"].clone();
            self.post(
                &format!("/sync/v1/jobs/{id}/finish"),
                &machine,
                json!({ "ok": true, "scanned": 3, "changed": 3, "bytes": 4096 }),
            )
            .await
            .is(204);
        }
    }

    /// The volume paths on the machines' list, one per line.
    async fn snapshot_nodes(&self, token: &str) -> String {
        let nodes: NodesSnapshot = serde_json::from_value(self.get("/sync/v1/nodes", token).await.ok().body).unwrap();
        nodes
            .storages
            .iter()
            .flat_map(|s| s.volumes.iter().map(|v| v.path.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn machine_token(&self, team: i64, name: &str) -> String {
        let r = self
            .post(
                &format!("/api/v1/teams/{team}/tokens"),
                &self.root,
                json!({ "name": name }),
            )
            .await
            .ok();
        r.body["token"].as_str().unwrap().to_string()
    }

    async fn snapshot(&self, token: &str) -> Snapshot {
        serde_json::from_value(self.get("/sync/v1/snapshot", token).await.ok().body).unwrap()
    }
}

struct Tree {
    storage: i64,
    /// The group `lab-admin`.
    lab: i64,
    /// Volume id of `Dataset`.
    dataset: i64,
    /// Where to POST to create below `Dataset/Audio` and below `Code`.
    audio: String,
    code: String,
}

fn names(v: &Value, key: &str) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x[key].as_str().unwrap().to_string())
        .collect()
}

// ---- AUTH-01 ------------------------------------------------------------------------------

#[tokio::test]
async fn login_sessions_and_logout() {
    let t = T::new().await;
    // wrong password and unknown login are the same answer
    for (login, pw) in [("root", "wrong-password"), ("nobody", ROOT_PW), ("", ""), ("a b", "x")] {
        t.post("/api/v1/auth/login", "", json!({ "login": login, "password": pw }))
            .await
            .is(401);
    }
    assert_eq!(t.get("/api/v1/me", "").await.status, 401);
    assert_eq!(t.get("/api/v1/me", "not-a-session").await.status, 401);

    // the cookie works as well as the bearer token, and is locked down
    let r = t
        .post(
            "/api/v1/auth/login",
            "",
            json!({ "login": "ROOT", "password": ROOT_PW }),
        )
        .await
        .ok();
    let cookie = r.headers[SET_COOKIE].to_str().unwrap().to_string();
    for attr in ["HttpOnly", "SameSite=Strict", "Secure", "Path=/"] {
        assert!(cookie.contains(attr), "{cookie}");
    }
    let session = cookie.split(';').next().unwrap().to_string();
    let req = Request::get("/api/v1/me")
        .header(COOKIE, &session)
        .body(Body::empty())
        .unwrap();
    let me = t.send(req).await.ok();
    assert_eq!(me.body["account"]["login"], "root");
    assert_eq!(me.body["account"]["is_system_admin"], true);

    // logout ends that session and only that one
    let token = r.body["token"].as_str().unwrap().to_string();
    t.post("/api/v1/auth/logout", &token, Value::Null).await.is(204);
    assert_eq!(t.get("/api/v1/me", &token).await.status, 401);
    assert_eq!(t.get("/api/v1/me", &t.root).await.status, 200);

    // the database holds neither the password nor a session token, only hashes
    let stored: String = t.app.db.raw(|c| {
        c.query_row(
            "SELECT (SELECT group_concat(password_hash) FROM accounts) || ' ' ||
                    (SELECT group_concat(hex(token_hash)) FROM sessions)",
            [],
            |r| r.get(0),
        )
        .unwrap()
    });
    assert!(stored.starts_with("$y$"), "{stored}");
    assert!(!stored.contains(ROOT_PW));
    assert!(!stored.to_lowercase().contains(&t.root.to_lowercase()));
}

/// DESIGN §8: older schemes log in and are upgraded on the spot; md5 never logs in.
#[tokio::test]
async fn imported_hashes_log_in_and_are_upgraded() {
    let t = T::new().await;
    // `openssl passwd -6 / -1 -salt saltsalt password`, as an import would bring them.
    let sha512 = "$6$saltsalt$qFmFH.bQmmtXzyBY0s9v7Oicd2z4XSIecDzlB5KiA2/jctKu9YterLp8wwnSq.qc.eoxqOmSuNp2xS0ktL3nh/";
    let md5 = "$1$saltsalt$qjXMvbEw8oaL.CzflDtaK/";
    t.app.db.raw(|c| {
        c.execute(
            "INSERT INTO accounts (login, password_hash) VALUES ('old', ?1), ('older', ?2)",
            [sha512, md5],
        )
        .unwrap()
    });
    let stored = |login: &str| -> String {
        t.app.db.raw(|c| {
            c.query_row("SELECT password_hash FROM accounts WHERE login = ?1", [login], |r| {
                r.get(0)
            })
            .unwrap()
        })
    };
    t.post(
        "/api/v1/auth/login",
        "",
        json!({ "login": "old", "password": "wrong-password" }),
    )
    .await
    .is(401);
    assert_eq!(stored("old"), sha512, "a failed login changes nothing");
    t.login("old", "password").await;
    assert!(
        stored("old").starts_with("$y$"),
        "upgraded to yescrypt while the plaintext was at hand"
    );
    t.login("old", "password").await;
    t.post(
        "/api/v1/auth/login",
        "",
        json!({ "login": "older", "password": "password" }),
    )
    .await
    .is(401);
    assert_eq!(stored("older"), md5);
}

#[tokio::test]
async fn login_attempts_are_limited() {
    let t = T::new().await;
    t.post(
        "/api/v1/accounts",
        &t.root,
        json!({ "login": "carol", "password": "carol-password" }),
    )
    .await
    .ok();
    for _ in 0..5 {
        t.post(
            "/api/v1/auth/login",
            "",
            json!({ "login": "carol", "password": "nope-nope" }),
        )
        .await
        .is(401);
    }
    // now even the right password waits
    let r = t
        .post(
            "/api/v1/auth/login",
            "",
            json!({ "login": "carol", "password": "carol-password" }),
        )
        .await
        .is(429);
    assert!(r.headers[RETRY_AFTER].to_str().unwrap().parse::<u64>().unwrap() >= 1);
    // spelling the login differently does not get around it
    t.post(
        "/api/v1/auth/login",
        "",
        json!({ "login": " Carol ", "password": "carol-password" }),
    )
    .await
    .is(429);
}

#[tokio::test]
async fn malformed_requests() {
    let t = T::new().await;
    // not JSON, unknown field, wrong type: all 422 with an error text
    let req = Request::post("/api/v1/orgs")
        .header(AUTHORIZATION, format!("Bearer {}", t.root))
        .body(Body::from("name=x"))
        .unwrap();
    let r = t.send(req).await.is(422);
    assert!(r.body["error"].as_str().unwrap().contains("application/json"));
    t.post("/api/v1/orgs", &t.root, json!({ "name": "x", "admin": true }))
        .await
        .is(422);
    t.post("/api/v1/orgs", &t.root, json!({ "name": 7 })).await.is(422);
    // endpoints that are not built yet say so
    t.get("/api/v1/resources", &t.root).await.is(501);
    assert_eq!(t.get("/healthz", "").await.status, 200);
}

// ---- SVC-01 -------------------------------------------------------------------------------

#[tokio::test]
async fn orgs_teams_and_ranges() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    let org_admin = t.account("oa").await;
    let team_admin = t.account("ta").await;
    let outsider = t.account("out").await;

    // nobody but the system admin touches orgs or admin lists of orgs
    t.post("/api/v1/orgs", &org_admin, json!({ "name": "other" }))
        .await
        .is(403);
    t.put(
        &format!("/api/v1/orgs/{org}/admins"),
        &t.root,
        json!({ "accounts": ["oa"] }),
    )
    .await
    .ok();
    t.put(
        &format!("/api/v1/orgs/{org}/admins"),
        &org_admin,
        json!({ "accounts": ["oa", "ta"] }),
    )
    .await
    .is(403);
    t.put(
        &format!("/api/v1/orgs/{org}/admins"),
        &t.root,
        json!({ "accounts": ["ghost"] }),
    )
    .await
    .is(404);
    // the org admin appoints team admins; a team admin cannot
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &team_admin,
        json!({ "accounts": ["ta"] }),
    )
    .await
    .is(403);
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &org_admin,
        json!({ "accounts": ["ta"] }),
    )
    .await
    .ok();

    // what each of them sees
    assert_eq!(
        names(&t.get("/api/v1/orgs", &org_admin).await.ok().body, "name"),
        ["ntu"]
    );
    assert_eq!(
        names(&t.get("/api/v1/orgs", &team_admin).await.ok().body, "name"),
        ["ntu"]
    );
    assert!(names(&t.get("/api/v1/orgs", &outsider).await.ok().body, "name").is_empty());
    t.get(&format!("/api/v1/teams/{team}"), &outsider).await.is(403);
    let seen = t.get(&format!("/api/v1/teams/{team}"), &team_admin).await.ok();
    assert_eq!(seen.body["uid_ranges"], json!([[5000, 5999]]));

    // ranges belong to the org admin (DESIGN §3)
    let path = format!("/api/v1/teams/{team}");
    t.patch(
        &path,
        &team_admin,
        json!({ "uid_ranges": [[5000, 5999], [7000, 7099]] }),
    )
    .await
    .is(403);
    t.patch(&path, &team_admin, json!({ "default_shell": "/bin/zsh" }))
        .await
        .is(403);
    let r = t
        .patch(
            &path,
            &org_admin,
            json!({ "uid_ranges": [[5000, 5999], [7000, 7099]], "default_shell": "/bin/zsh" }),
        )
        .await
        .ok();
    assert_eq!(r.body["uid_ranges"], json!([[5000, 5999], [7000, 7099]]));
    assert_eq!(r.body["default_shell"], "/bin/zsh");
    // below 1000, empty, overlapping (uid against gid too): refused
    for bad in [
        json!({ "uid_ranges": [[500, 999]] }),
        json!({ "uid_ranges": [[6000, 5999]] }),
        json!({ "uid_ranges": [[5000, 5999], [5999, 6100]] }),
        json!({ "gid_ranges": [[5500, 5600]] }),
        json!({ "uid_ranges": [] }),
        json!({ "default_shell": "bin/sh" }),
        json!({ "home_pattern": "/home/{username}:x" }),
    ] {
        t.patch(&path, &org_admin, bad.clone()).await.is(422);
    }

    // a range cannot be shrunk away from under a live id (§2.3)
    t.post(
        &format!("/api/v1/teams/{team}/users"),
        &team_admin,
        json!({ "username": "zed", "uid": 7001 }),
    )
    .await
    .ok();
    let r = t
        .patch(&path, &org_admin, json!({ "uid_ranges": [[5000, 5999]] }))
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().contains("zed"));

    // an org with teams stays; a team goes only with its name spelled out
    t.delete(&format!("/api/v1/orgs/{org}"), &t.root).await.is(409);
    t.delete(&path, &org_admin).await.is(422);
    t.delete(&format!("{path}?confirm=nlplab"), &team_admin).await.is(403);
    t.delete(&format!("{path}?confirm=nlplab"), &org_admin).await.is(204);
    t.get(&path, &t.root).await.is(404);
    t.delete(&format!("/api/v1/orgs/{org}"), &t.root).await.is(204);
}

#[tokio::test]
async fn accounts_are_the_system_admins_business() {
    let t = T::new().await;
    let other = t.account("other").await;
    t.get("/api/v1/accounts", &other).await.is(403);
    t.post(
        "/api/v1/accounts",
        &other,
        json!({ "login": "x", "password": "x-password" }),
    )
    .await
    .is(403);
    t.post(
        "/api/v1/accounts",
        &t.root,
        json!({ "login": "other", "password": "y-password" }),
    )
    .await
    .is(409);
    t.post(
        "/api/v1/accounts",
        &t.root,
        json!({ "login": "short", "password": "short" }),
    )
    .await
    .is(422);
    let list = t.get("/api/v1/accounts", &t.root).await.ok();
    assert_eq!(names(&list.body, "login"), ["other", "root"]);
    assert!(!list.body.to_string().contains("$y$"), "no hash leaves the API");
    let root_id = list.body[1]["id"].as_i64().unwrap();
    let other_id = list.body[0]["id"].as_i64().unwrap();

    // the last system admin cannot be demoted or deleted, and nobody deletes themselves
    t.patch(
        &format!("/api/v1/accounts/{root_id}"),
        &t.root,
        json!({ "is_system_admin": false }),
    )
    .await
    .is(409);
    t.delete(&format!("/api/v1/accounts/{root_id}"), &t.root).await.is(422);

    // a reset ends the account's sessions
    t.put(
        &format!("/api/v1/accounts/{other_id}/password"),
        &t.root,
        json!({ "password": "new-password-2" }),
    )
    .await
    .is(204);
    assert_eq!(t.get("/api/v1/me", &other).await.status, 401);
    t.login("other", "new-password-2").await;
    t.delete(&format!("/api/v1/accounts/{other_id}"), &t.root).await.is(204);
    t.post(
        "/api/v1/auth/login",
        "",
        json!({ "login": "other", "password": "new-password-2" }),
    )
    .await
    .is(401);
}

// ---- SVC-03, SVC-04 -----------------------------------------------------------------------

#[tokio::test]
async fn users_follow_the_invariants() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let users = format!("/api/v1/teams/{team}/users");

    // uids: lowest free in range when not given
    let a = t
        .post(
            &users,
            &t.root,
            json!({ "username": "alice", "full_name": "Alice: Wang" }),
        )
        .await
        .ok();
    assert_eq!(
        (a.body["uid"].as_i64(), a.body["gid"].as_i64()),
        (Some(5000), Some(5000))
    );
    assert_eq!(a.body["has_password"], false);
    let b = t
        .post(&users, &t.root, json!({ "username": "bob", "uid": 5002 }))
        .await
        .ok();
    let c = t.post(&users, &t.root, json!({ "username": "carol" })).await.ok();
    assert_eq!(c.body["uid"], 5001, "the gap is filled first");
    t.post(&users, &t.root, json!({ "username": "dave", "uid": 5002 }))
        .await
        .is(409);
    t.post(&users, &t.root, json!({ "username": "dave", "uid": 6500 }))
        .await
        .is(422);
    t.post(&users, &t.root, json!({ "username": "dave", "uid": 999 }))
        .await
        .is(422);
    t.post(&users, &t.root, json!({ "username": "alice" })).await.is(409);
    for bad in ["Alice", "a:b", "docker", "sudo", "wheel", "", "9lives", "a b"] {
        t.post(&users, &t.root, json!({ "username": bad })).await.is(422);
    }
    t.post(
        &users,
        &t.root,
        json!({ "username": "dave", "shell": "/bin/sh\nroot::0:0" }),
    )
    .await
    .is(422);
    t.post(&users, &t.root, json!({ "username": "dave", "home": "relative/home" }))
        .await
        .is(422);
    t.post(&users, &t.root, json!({ "username": "dave", "nonsense": 1 }))
        .await
        .is(422);

    // invariant 4: every user has a user group with gid = uid, and it follows the user
    let groups = t.get(&format!("/api/v1/teams/{team}/groups"), &t.root).await.ok();
    assert_eq!(names(&groups.body, "name"), ["alice", "bob", "carol", "team-everyone"]);
    assert!(groups.body.as_array().unwrap()[..3].iter().all(|g| g["kind"] == "user"));
    let alice = format!("{users}/{}", a.id());
    let r = t
        .patch(&alice, &t.root, json!({ "username": "alicia", "uid": 5010 }))
        .await
        .ok();
    assert_eq!(
        (r.body["uid"].as_i64(), r.body["gid"].as_i64()),
        (Some(5010), Some(5010))
    );
    let groups = t.get(&format!("/api/v1/teams/{team}/groups"), &t.root).await.ok();
    let g = &groups.body.as_array().unwrap()[0];
    assert_eq!((g["name"].as_str(), g["gid"].as_i64()), (Some("alicia"), Some(5010)));
    // a name or uid somebody else holds is refused, including a group's name
    t.patch(&alice, &t.root, json!({ "username": "bob" })).await.is(409);
    t.patch(&alice, &t.root, json!({ "uid": 5002 })).await.is(409);
    t.post(
        &format!("/api/v1/teams/{team}/groups"),
        &t.root,
        json!({ "name": "gpu" }),
    )
    .await
    .ok();
    t.patch(&alice, &t.root, json!({ "username": "gpu" })).await.is(409);
    t.post(&users, &t.root, json!({ "username": "gpu" })).await.is(409);

    // invariant 3: the primary gid is the own uid or a normal group, never another user's group
    t.patch(&alice, &t.root, json!({ "gid": 5002 })).await.is(422);
    t.patch(&alice, &t.root, json!({ "gid": 6500 })).await.ok();
    let r = t.patch(&alice, &t.root, json!({ "uid": 5011 })).await.ok();
    assert_eq!(
        r.body["gid"], 6500,
        "a primary gid that is a group stays when the uid moves"
    );
    t.patch(
        &alice,
        &t.root,
        json!({ "home": "/data/alicia", "shell": "/bin/zsh", "locked": true }),
    )
    .await
    .ok();
    let r = t.patch(&alice, &t.root, json!({ "home": null })).await.ok();
    assert_eq!(
        (r.body["home"].clone(), r.body["shell"].as_str()),
        (Value::Null, Some("/bin/zsh"))
    );

    // a path into another team's user is a 404
    t.get(&format!("/api/v1/teams/9999/users/{}", b.id()), &t.root)
        .await
        .is(404);
    // deleting takes the user group along
    t.delete(&format!("{users}/{}", b.id()), &t.root).await.is(204);
    let groups = t.get(&format!("/api/v1/teams/{team}/groups"), &t.root).await.ok();
    assert_eq!(names(&groups.body, "name"), ["alicia", "carol", "gpu", "team-everyone"]);
}

#[tokio::test]
async fn passwords_accounts_and_host_groups() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let users = format!("/api/v1/teams/{team}/users");
    let machine = t.machine_token(team, "node01").await;
    let (alice, alice_s) = t.member(team, "alice").await;
    let (bob, bob_s) = t.member(team, "bob").await;
    let team_admin = t.account("ta").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["ta"] }),
    )
    .await
    .ok();

    // the account made with the user has the user's password; hashes are the same string
    let me = t.get("/api/v1/me", &alice_s).await.ok();
    assert_eq!(me.body["users"][0]["username"], "alice");
    assert_eq!(me.body["users"][0]["has_password"], true);
    let hash_of = |snap: &Snapshot, name: &str| {
        snap.users
            .iter()
            .find(|u| u.username == name)
            .unwrap()
            .crypt_hash
            .clone()
    };
    let before = hash_of(&t.snapshot(&machine).await, "alice");
    assert!(before.starts_with("$y$"));

    // what members see of each other is what /etc/passwd shows; admins see everything
    let seen = t.get(&users, &alice_s).await.ok();
    let (own, other) = (&seen.body[0], &seen.body[1]);
    assert!(own.get("email").is_some() && own.get("admin_extra").is_none());
    assert!(other.get("email").is_none() && other.get("locked").is_none());
    let seen = t.get(&format!("{users}/{bob}"), &team_admin).await.ok();
    assert!(seen.body.get("admin_extra").is_some());

    // members manage nobody
    t.post(&users, &alice_s, json!({ "username": "eve" })).await.is(403);
    t.patch(&format!("{users}/{bob}"), &alice_s, json!({ "locked": true }))
        .await
        .is(403);
    t.put(
        &format!("{users}/{bob}/password"),
        &alice_s,
        json!({ "password": "hijacked-pw" }),
    )
    .await
    .is(403);
    t.delete(&format!("{users}/{bob}"), &alice_s).await.is(403);

    // docker / sudo: team admin and above only (§2.8), and it reaches the snapshot
    let hg = format!("{users}/{alice}/host-groups");
    t.put(&hg, &alice_s, json!({ "host_groups": ["sudo"] })).await.is(403);
    t.put(&hg, &team_admin, json!({ "host_groups": ["root"] }))
        .await
        .is(422);
    let r = t
        .put(&hg, &team_admin, json!({ "host_groups": ["sudo", "docker"] }))
        .await
        .ok();
    assert_eq!(r.body["host_groups"], json!(["docker", "sudo"]));
    let snap = t.snapshot(&machine).await;
    assert_eq!(snap.users[0].host_groups.len(), 2);
    t.put(&hg, &team_admin, json!({ "host_groups": [] })).await.ok();

    // an admin reset changes the machine password, not the portal login behind it
    t.put(
        &format!("{users}/{alice}/password"),
        &team_admin,
        json!({ "password": "reset-by-admin" }),
    )
    .await
    .is(204);
    assert_ne!(hash_of(&t.snapshot(&machine).await, "alice"), before);
    t.login("alice", "alice-password").await;
    t.post(
        "/api/v1/auth/login",
        "",
        json!({ "login": "alice", "password": "reset-by-admin" }),
    )
    .await
    .is(401);

    // changing one's own password needs the old one; it becomes both passwords and ends
    // the other sessions
    let second = t.login("alice", "alice-password").await;
    t.put(
        "/api/v1/me/password",
        &alice_s,
        json!({ "old_password": "wrong-one", "new_password": "alice-new-pw" }),
    )
    .await
    .is(422);
    t.put(
        "/api/v1/me/password",
        &alice_s,
        json!({ "old_password": "alice-password", "new_password": "short" }),
    )
    .await
    .is(422);
    t.put(
        "/api/v1/me/password",
        &alice_s,
        json!({ "old_password": "alice-password", "new_password": "alice-new-pw" }),
    )
    .await
    .is(204);
    assert_eq!(t.get("/api/v1/me", &alice_s).await.status, 200);
    assert_eq!(t.get("/api/v1/me", &second).await.status, 401);
    t.login("alice", "alice-new-pw").await;
    let after = hash_of(&t.snapshot(&machine).await, "alice");
    use portal_core::password::{PasswordVerifier, VerifyResult};
    let verify = |h: &str, p: &str| t.app.crypt.verify(&portal_core::vo::CryptHash::parse(h).unwrap(), p);
    assert_eq!(verify(&after, "alice-new-pw"), VerifyResult::Ok);
    assert_eq!(verify(&after, "reset-by-admin"), VerifyResult::Wrong);
    assert_eq!(
        hash_of(&t.snapshot(&machine).await, "bob"),
        hash_of(&snap, "bob"),
        "bob is untouched"
    );
    // the system admin's reset of the portal password is the machine password too
    let accounts = t.get("/api/v1/accounts", &t.root).await.ok().body;
    let alice_account = accounts
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["login"] == "alice")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    t.put(
        &format!("/api/v1/accounts/{alice_account}/password"),
        &team_admin,
        json!({ "password": "root-gave-this" }),
    )
    .await
    .is(403);
    t.put(
        &format!("/api/v1/accounts/{alice_account}/password"),
        &t.root,
        json!({ "password": "root-gave-this" }),
    )
    .await
    .is(204);
    t.login("alice", "root-gave-this").await;
    let after = hash_of(&t.snapshot(&machine).await, "alice");
    assert_eq!(verify(&after, "root-gave-this"), VerifyResult::Ok);
    assert_eq!(verify(&after, "alice-new-pw"), VerifyResult::Wrong);

    // linking: one user per team for an account; unlinking leaves the account alone
    t.put(
        &format!("{users}/{bob}/account"),
        &team_admin,
        json!({ "login": "alice" }),
    )
    .await
    .is(409);
    t.put(&format!("{users}/{bob}/account"), &team_admin, json!({ "login": null }))
        .await
        .ok();
    let me = t.get("/api/v1/me", &bob_s).await.ok();
    assert_eq!(me.body["users"], json!([]));
    t.put(
        &format!("{users}/{bob}/account"),
        &team_admin,
        json!({ "login": "bob" }),
    )
    .await
    .ok();
    // deleting the user keeps the account (§2.5)
    t.delete(&format!("{users}/{bob}"), &team_admin).await.is(204);
    assert_eq!(t.get("/api/v1/me", &bob_s).await.ok().body["account"]["login"], "bob");
}

// ---- SVC-05, AUTHZ-02 ---------------------------------------------------------------------

#[tokio::test]
async fn groups_and_their_roles() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let groups = format!("/api/v1/teams/{team}/groups");
    let (alice, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let (_, carol_s) = t.member(team, "carol").await;
    let (_, dave_s) = t.member(team, "dave").await;

    // a project of one's own: owned by the creator, gid allocated, capped (§10.1)
    let g = t.post(&groups, &alice_s, json!({ "name": "llm-proj" })).await.ok();
    assert_eq!(
        (g.body["gid"].as_i64(), g.body["owner_user_id"].as_i64()),
        (Some(6501), Some(alice))
    );
    // whoever starts a project is in it; an owner named by an admin is not added
    let detail = t.get(&format!("/api/v1/groups/{}", g.id()), &alice_s).await.ok();
    assert_eq!(detail.body["members"], json!(["alice"]));
    t.post(&groups, &alice_s, json!({ "name": "pick-gid", "gid": 6550 }))
        .await
        .is(403);
    t.post(&groups, &alice_s, json!({ "name": "for-bob", "owner": "bob" }))
        .await
        .is(403);
    t.post(&groups, &alice_s, json!({ "name": "llm-proj" })).await.is(409);
    t.post(&groups, &alice_s, json!({ "name": "sudo" })).await.is(422);
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "max_owned_groups": 2 }),
    )
    .await
    .ok();
    t.post(&groups, &alice_s, json!({ "name": "second" })).await.ok();
    t.post(&groups, &alice_s, json!({ "name": "third" })).await.is(409);
    // somebody without a user in the team cannot
    let outsider = t.account("out").await;
    t.post(&groups, &outsider, json!({ "name": "mine" })).await.is(403);
    // admins pick the gid and the owner, inside the gid ranges
    t.post(&groups, &t.root, json!({ "name": "gpu", "gid": 5500 }))
        .await
        .is(422);
    t.post(&groups, &t.root, json!({ "name": "gpu", "gid": 6500 }))
        .await
        .is(409);
    let gpu = t
        .post(&groups, &t.root, json!({ "name": "gpu", "gid": 6510, "owner": "bob" }))
        .await
        .ok()
        .id();
    assert_eq!(
        t.get(&format!("/api/v1/groups/{gpu}"), &t.root).await.ok().body["members"],
        json!([])
    );

    // owner: admins and members. group admin: members only. member: nothing.
    let proj = format!("/api/v1/groups/{}", g.id());
    t.put(&format!("{proj}/admins"), &bob_s, json!({ "users": ["bob"] }))
        .await
        .is(403);
    t.put(&format!("{proj}/admins"), &alice_s, json!({ "users": ["bob"] }))
        .await
        .ok();
    t.put(&format!("{proj}/admins"), &bob_s, json!({ "users": ["bob", "carol"] }))
        .await
        .is(403);
    // putting people in takes their yes: the managers invite (§2.4)
    let r = t
        .put(
            &format!("{proj}/members"),
            &bob_s,
            json!({ "users": ["carol", "dave"] }),
        )
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().contains("invite"));
    let r = t
        .post(
            &format!("{proj}/invitations"),
            &bob_s,
            json!({ "users": ["carol", "dave", "carol"] }),
        )
        .await
        .ok();
    assert_eq!(
        (r.body["members"].clone(), r.body["invited"].clone()),
        (json!(["alice"]), json!(["carol", "dave"]))
    );
    assert_eq!(
        (r.body["owner"].as_str(), r.body["admins"].clone()),
        (Some("alice"), json!(["bob"]))
    );
    let answer = |what: &str| format!("/api/v1/me/invitations/{}/{what}", g.id());
    t.post(&answer("accept"), &carol_s, json!({})).await.ok();
    t.post(&answer("decline"), &dave_s, json!({})).await.is(204);
    t.post(&answer("accept"), &dave_s, json!({})).await.is(404);
    let r = t.get(&proj, &bob_s).await.ok();
    assert_eq!(
        (r.body["members"].clone(), r.body["invited"].clone()),
        (json!(["alice", "carol"]), json!([]))
    );
    t.put(&format!("{proj}/members"), &carol_s, json!({ "users": [] }))
        .await
        .is(403);
    t.post(&format!("{proj}/invitations"), &carol_s, json!({ "users": ["dave"] }))
        .await
        .is(403);
    t.put(&format!("{proj}/members"), &alice_s, json!({ "users": ["ghost"] }))
        .await
        .is(404);

    // The display name is free text and the owner's; the id (the POSIX name) is not.
    let r = t
        .patch(&proj, &alice_s, json!({ "display_name": "  語音辨識  ASR v2.0 " }))
        .await
        .ok();
    assert_eq!(r.body["display_name"], "語音辨識 ASR v2.0");
    assert_eq!(r.body["name"], json!(detail.body["name"]), "the id stays");
    t.patch(&proj, &alice_s, json!({ "name": "renamed" })).await.is(403);
    t.patch(&proj, &bob_s, json!({ "display_name": "x" })).await.is(403);
    t.patch(&proj, &alice_s, json!({ "display_name": "a\u{7}b" }))
        .await
        .is(422);
    let made = t
        .post(
            &groups,
            &t.root,
            json!({ "name": "nlp-2", "display_name": "NLP 組 2.0" }),
        )
        .await
        .ok();
    assert_eq!(made.body["display_name"], "NLP 組 2.0");
    t.post(&groups, &t.root, json!({ "name": "NLP 組" })).await.is(422);
    // only team admins move ownership or rename
    t.put(&format!("{proj}/owner"), &alice_s, json!({ "user": "bob" }))
        .await
        .is(403);
    t.patch(&proj, &alice_s, json!({ "name": "renamed" })).await.is(403);
    t.delete(&proj, &alice_s).await.is(403);

    // one's own user group: nobody but its user, and nothing else to change (invariant 4)
    let all = t.get(&groups, &alice_s).await.ok();
    let own = all
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == "alice")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let own = format!("/api/v1/groups/{own}");
    t.put(&format!("{own}/members"), &alice_s, json!({ "users": ["bob"] }))
        .await
        .is(422);
    t.put(&format!("{own}/members"), &bob_s, json!({ "users": [] }))
        .await
        .is(403);
    t.patch(&own, &t.root, json!({ "gid": 6520 })).await.is(422);
    t.put(&format!("{own}/owner"), &t.root, json!({ "user": "bob" }))
        .await
        .is(422);
    t.delete(&own, &t.root).await.is(422);

    // max_groups_per_user: nobody is added past it (§10.5), not even into a group of their own;
    // team-everyone counts, as it is a group on the nodes
    let (_, erin_s) = t.member(team, "erin").await;
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "max_groups_per_user": 2 }),
    )
    .await
    .ok();
    let r = t
        .put(
            &format!("/api/v1/groups/{gpu}/members"),
            &t.root,
            json!({ "users": ["carol", "erin"] }),
        )
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().contains("carol") && !r.body["error"].as_str().unwrap().contains("erin"));
    t.put(
        &format!("/api/v1/groups/{gpu}/members"),
        &t.root,
        json!({ "users": ["erin"] }),
    )
    .await
    .ok();
    t.post(&groups, &erin_s, json!({ "name": "erins" })).await.is(409);
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "max_groups_per_user": null }),
    )
    .await
    .ok();
    t.post(&groups, &erin_s, json!({ "name": "erins" })).await.ok();

    // invariant 7: a group that is a primary gid goes only with force, which moves the users back
    let users = format!("/api/v1/teams/{team}/users");
    t.patch(&format!("{users}/{alice}"), &t.root, json!({ "gid": 6510 }))
        .await
        .ok();
    // changing the gid of the group carries the users along
    t.patch(
        &format!("/api/v1/groups/{gpu}"),
        &t.root,
        json!({ "gid": 6511, "name": "gpus" }),
    )
    .await
    .ok();
    assert_eq!(t.get(&format!("{users}/{alice}"), &t.root).await.ok().body["gid"], 6511);
    t.delete(&format!("/api/v1/groups/{gpu}"), &t.root).await.is(409);
    t.delete(&format!("/api/v1/groups/{gpu}?force=true"), &t.root)
        .await
        .is(204);
    assert_eq!(t.get(&format!("{users}/{alice}"), &t.root).await.ok().body["gid"], 5000);
    // deleting the owner leaves the group without one (invariant 6)
    t.delete(&format!("{users}/{alice}"), &t.root).await.is(204);
    assert_eq!(t.get(&proj, &t.root).await.ok().body["owner"], Value::Null);
}

// ---- SVC-06 -------------------------------------------------------------------------------

#[tokio::test]
async fn self_service() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (alice, alice_s) = t.member(team, "alice").await;
    let (bob, _) = t.member(team, "bob").await;
    let machine = t.machine_token(team, "node01").await;

    // the whitelist, and only one's own user
    let r = t
        .patch(
            "/api/v1/me",
            &alice_s,
            json!({ "full_name": "Alice Wang", "email": "a@example.edu",
                                                "extra": { "line_id": "alice.w" } }),
        )
        .await
        .ok();
    assert_eq!(r.body["extra"]["line_id"], "alice.w");
    for forbidden in [
        json!({ "admin_extra": { "note": "x" } }),
        json!({ "uid": 5999 }),
        json!({ "host_groups": ["sudo"] }),
        json!({ "locked": false }),
    ] {
        t.patch("/api/v1/me", &alice_s, forbidden.clone()).await.is(422);
    }
    t.patch("/api/v1/me", &alice_s, json!({ "email": "not an address" }))
        .await
        .is(422);
    t.patch("/api/v1/me", &alice_s, json!({ "extra": [1, 2] }))
        .await
        .is(422);
    t.patch(&format!("/api/v1/me?user={bob}"), &alice_s, json!({ "full_name": "x" }))
        .await
        .is(404);
    // a GECOS that would forge a passwd line is defused on the way out (§2.6)
    t.patch("/api/v1/me", &alice_s, json!({ "full_name": "Alice:x,y" }))
        .await
        .ok();
    assert_eq!(t.snapshot(&machine).await.users[0].gecos, "Alicexy");

    // ssh keys
    let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPortalTestKeyAAAAAAAAAAAAAAAAAAAAAAAAAAAA alice@laptop";
    let k = t
        .post("/api/v1/me/ssh-keys", &alice_s, json!({ "key": key }))
        .await
        .is(201);
    assert_eq!(k.body["comment"], "alice@laptop");
    t.post("/api/v1/me/ssh-keys", &alice_s, json!({ "key": key }))
        .await
        .is(409);
    for bad in [
        "command=\"sh\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPortalTestKeyAAAA",
        "ssh-ed25519 AAAA\nssh-ed25519 BBBB",
        "ssh-dss AAAAB3NzaC1kc3MAAACBAJ",
    ] {
        t.post("/api/v1/me/ssh-keys", &alice_s, json!({ "key": bad }))
            .await
            .is(422);
    }
    assert_eq!(t.snapshot(&machine).await.users[0].ssh_keys, [key]);
    // a team admin manages the keys of a user nobody has claimed, a member does not
    let keys = format!("/api/v1/teams/{team}/users/{bob}/ssh-keys");
    t.post(&keys, &alice_s, json!({ "key": key })).await.is(403);
    t.post(&keys, &t.root, json!({ "key": key })).await.is(201);
    t.delete(&format!("/api/v1/me/ssh-keys/{}", k.id()), &alice_s)
        .await
        .is(204);
    t.delete(&format!("/api/v1/me/ssh-keys/{}", k.id()), &alice_s)
        .await
        .is(404);
    assert!(t
        .get("/api/v1/me/ssh-keys", &alice_s)
        .await
        .ok()
        .body
        .as_array()
        .unwrap()
        .is_empty());
    let _ = alice;
}

// ---- SVC-07, SYNC-01 ----------------------------------------------------------------------

#[tokio::test]
async fn machine_tokens_and_the_snapshot() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    t.member(team, "bob").await;
    let users = format!("/api/v1/teams/{team}/users");
    let g = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &t.root,
            json!({ "name": "gpu" }),
        )
        .await
        .ok()
        .id();
    t.put(
        &format!("/api/v1/groups/{g}/members"),
        &t.root,
        json!({ "users": ["bob", "alice"] }),
    )
    .await
    .ok();

    // issuing: admins only, plaintext exactly once, only the hash is kept
    let tokens = format!("/api/v1/teams/{team}/tokens");
    t.post(&tokens, &alice_s, json!({ "name": "node01" })).await.is(403);
    let issued = t.post(&tokens, &t.root, json!({ "name": "node01" })).await.is(201);
    let token = issued.body["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("apt_") && token.len() == 68);
    let list = t.get(&tokens, &t.root).await.ok();
    assert!(!list.body.to_string().contains(&token[4..]));
    assert_eq!(list.body[0]["last_used_at"], Value::Null);

    // no token, a wrong token, a session: no snapshot
    for bad in ["", "apt_0000", t.root.as_str()] {
        t.get("/sync/v1/snapshot", bad).await.is(401);
    }

    // the snapshot is the shape of DESIGN §4.2
    let r = t.get("/sync/v1/snapshot", &token).await.ok();
    let etag = r.headers[ETAG].to_str().unwrap().to_string();
    let snap: Snapshot = serde_json::from_value(r.body).unwrap();
    // the tag is a hash of the content, not the serial
    assert_eq!(etag.len(), 26, "{etag}");
    t.get_if("/sync/v1/snapshot", &token, &etag).await.is(304);
    assert_eq!(snap.team.name, "nlplab");
    assert_eq!(
        (snap.team.uid_ranges.clone(), snap.team.gid_ranges.clone()),
        (vec![(5000, 5999)], vec![(6500, 6599)])
    );
    assert_eq!(
        snap.users
            .iter()
            .map(|u| (u.username.as_str(), u.uid))
            .collect::<Vec<_>>(),
        [("alice", 5000), ("bob", 5001)]
    );
    assert!(snap.users[0].password_changed_days.unwrap() > 19000);
    assert_eq!(snap.users[0].home, None);
    let groups: Vec<_> = snap
        .groups
        .iter()
        .map(|g| (g.name.as_str(), g.gid, g.members.clone()))
        .collect();
    assert_eq!(
        groups,
        [
            ("alice", 5000, vec![]),
            ("bob", 5001, vec![]),
            ("team-everyone", 6500, vec!["alice".to_string(), "bob".to_string()]),
            ("gpu", 6501, vec!["alice".to_string(), "bob".to_string()])
        ]
    );
    assert!(t.get(&tokens, &t.root).await.ok().body[0]["last_used_at"].is_i64());

    // nothing changed: 304 and no body
    let poll = |etag: String| {
        let req = Request::get("/sync/v1/snapshot")
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(IF_NONE_MATCH, etag)
            .body(Body::empty())
            .unwrap();
        t.send(req)
    };
    let r = poll(etag.clone()).await.is(304);
    assert_eq!(r.body, Value::Null);
    assert_eq!(r.headers[ETAG].to_str().unwrap(), etag);
    // anything that reaches the machines moves the serial: lock, key, membership, range
    let alice = snap.users[0].uid;
    let alice_id = t.get(&users, &t.root).await.ok().body[0]["id"].as_i64().unwrap();
    let mut last = etag;
    for (method, path, body) in [
        ("PATCH", format!("{users}/{alice_id}"), json!({ "locked": true })),
        (
            "PUT",
            format!("/api/v1/groups/{g}/members"),
            json!({ "users": ["bob"] }),
        ),
        (
            "PATCH",
            format!("/api/v1/teams/{team}"),
            json!({ "gid_ranges": [[6500, 6599], [8000, 8009]] }),
        ),
        (
            "PUT",
            format!("{users}/{alice_id}/host-groups"),
            json!({ "host_groups": ["docker"] }),
        ),
    ] {
        t.call(method, &path, &t.root, body).await.ok();
        let r = poll(last.clone()).await.is(200);
        let now = r.headers[ETAG].to_str().unwrap().to_string();
        assert_ne!(now, last, "{path}");
        last = now;
    }
    // a member list sent again unchanged does not
    t.put(
        &format!("/api/v1/groups/{g}/members"),
        &t.root,
        json!({ "users": ["bob"] }),
    )
    .await
    .ok();
    poll(last.clone()).await.is(304);
    let snap = t.snapshot(&token).await;
    assert!(snap.users[0].locked && snap.users[0].uid == alice);

    // revoked: 401 at once; another team's token never sees this team
    let id = issued.id();
    t.delete(&format!("/api/v1/teams/9999/tokens/{id}"), &t.root)
        .await
        .is(404);
    t.delete(&format!("{tokens}/{id}"), &t.root).await.is(204);
    t.get("/sync/v1/snapshot", &token).await.is(401);
    assert!(t.get(&tokens, &t.root).await.ok().body[0]["revoked_at"].is_i64());
}

// ---- STO-01 … STO-04, SYNC-02 -------------------------------------------------------------

#[tokio::test]
async fn storages_volumes_and_the_node_list() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    let (alice, alice_s) = t.member(team, "alice").await;
    let (bob, bob_s) = t.member(team, "bob").await;
    let (_, carol_s) = t.member(team, "carol").await;
    let team_admin = t.account("ta").await;
    let org_admin = t.account("oa").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["ta"] }),
    )
    .await
    .ok();
    t.put(
        &format!("/api/v1/orgs/{org}/admins"),
        &t.root,
        json!({ "accounts": ["oa"] }),
    )
    .await
    .ok();
    let machine = t.machine_token(team, "node01").await;

    // a storage is registered by where it is on the NAS, by the org admin (§10.1, §10.6)
    let storages = format!("/api/v1/teams/{team}/storages");
    let body = json!({ "name": "nas07", "nfs_host": "10.0.0.7", "nfs_path": "/mnt/MainPool//Storage/" });
    t.post(&storages, &team_admin, body.clone()).await.is(403);
    for bad in [
        json!({ "name": "nas07", "nfs_host": "nas07.local", "nfs_path": "/mnt/MainPool/Storage" }),
        json!({ "name": "nas07", "nfs_host": "10.0.0.7", "nfs_path": "mnt/MainPool/Storage" }),
        json!({ "name": "nas07", "nfs_host": "10.0.0.7", "nfs_path": "/mnt/../etc" }),
        json!({ "name": "nas07", "nfs_host": "10.0.0.7", "nfs_path": "/" }),
        json!({ "name": "nas 07", "nfs_host": "10.0.0.7", "nfs_path": "/mnt/x" }),
    ] {
        t.post(&storages, &org_admin, bad.clone()).await.is(422);
    }
    let s = t.post(&storages, &org_admin, body.clone()).await.is(201);
    assert_eq!(s.body["nfs_path"], "/mnt/MainPool/Storage");
    t.post(&storages, &org_admin, body).await.is(409);
    let storage = s.id();
    assert_eq!(names(&t.get(&storages, &alice_s).await.ok().body, "name"), ["nas07"]);

    let tpl = t.get("/api/v1/volume-templates", &alice_s).await.ok();
    assert_eq!(names(&tpl.body, "key"), ["dataset", "models"]);

    // directly in the storage: team admins, until it is opened; every volume has a group
    let groups = format!("/api/v1/teams/{team}/groups");
    let lab = t
        .post(&groups, &team_admin, json!({ "name": "lab-admin" }))
        .await
        .ok()
        .id();
    let llm = t.post(&groups, &alice_s, json!({ "name": "llm-proj" })).await.ok().id();
    let vision = t.post(&groups, &bob_s, json!({ "name": "vision" })).await.ok().id();
    let root = format!("/api/v1/storages/{storage}/volumes");
    t.post(&root, &alice_s, json!({ "name": "Dataset", "group": llm }))
        .await
        .is(403);
    t.post(&root, &team_admin, json!({ "name": "Dataset" })).await.is(422);
    let made = t
        .post(&root, &team_admin, json!({ "name": "Dataset", "group": lab }))
        .await
        .is(201);
    assert_eq!(names(&made.body, "path"), ["Dataset"]);
    assert_eq!(
        (made.body[0]["child_policy"].clone(), made.body[0]["parent_id"].clone()),
        (json!("managers"), Value::Null)
    );
    let dataset = made.body[0]["id"].as_i64().unwrap();
    let code = t
        .volume(&root, &team_admin, json!({ "name": "Code", "group": lab }))
        .await;
    // what goes for creating in the storage is the team admin's to say
    let st = format!("/api/v1/storages/{storage}");
    t.patch(&st, &alice_s, json!({ "child_policy": "everyone" }))
        .await
        .is(403);
    t.patch(&st, &team_admin, json!({ "child_policy": "members" }))
        .await
        .is(422);
    t.patch(&st, &team_admin, json!({ "child_template": "nope" }))
        .await
        .is(404);
    t.patch(&st, &team_admin, json!({ "name": "nas08" })).await.is(403);
    // where people find it on the servers: the org's to say, like where it is on the NAS
    t.patch(&st, &team_admin, json!({ "server_path": "/data/nas07" }))
        .await
        .is(403);
    for bad in ["data/nas07", "/data/../etc", "/", "/data/\nx"] {
        t.patch(&st, &t.root, json!({ "server_path": bad })).await.is(422);
    }
    let r = t
        .patch(&st, &t.root, json!({ "server_path": " /data//nas07/ " }))
        .await
        .ok();
    assert_eq!(r.body["server_path"], "/data/nas07");
    assert_eq!(t.get(&st, &alice_s).await.ok().body["server_path"], "/data/nas07");
    t.patch(&st, &t.root, json!({ "server_path": null })).await.ok();
    assert_eq!(t.get(&st, &alice_s).await.ok().body["server_path"], Value::Null);
    let r = t
        .patch(&st, &team_admin, json!({ "child_policy": "everyone" }))
        .await
        .ok();
    assert_eq!(r.body["child_policy"], "everyone");
    let own = t
        .volume(&root, &alice_s, json!({ "name": "Scratch", "group": llm }))
        .await;
    t.patch(&st, &team_admin, json!({ "child_policy": "managers" }))
        .await
        .ok();
    t.delete(&format!("/api/v1/volumes/{own}"), &alice_s).await.is(202);
    t.work(team).await;
    t.post(&format!("/api/v1/volumes/{own}/purge"), &team_admin, json!({}))
        .await
        .is(202);
    t.work(team).await;
    t.get(&format!("/api/v1/volumes/{own}"), &team_admin).await.is(404);

    // a category below `Dataset`: made plain, it passes the default template on (§10.3)
    let r = t
        .patch(
            &format!("/api/v1/volumes/{dataset}"),
            &team_admin,
            json!({ "child_template": "dataset" }),
        )
        .await
        .ok();
    assert_eq!(r.body["child_template"], "dataset");
    let made = t
        .post(
            &format!("/api/v1/volumes/{dataset}/children"),
            &team_admin,
            json!({ "name": "Audio", "group": lab }),
        )
        .await
        .is(201);
    assert_eq!(names(&made.body, "path"), ["Dataset/Audio"]);
    assert_eq!(made.body[0]["child_template"], "dataset");
    let audio = made.body[0]["id"].as_i64().unwrap();
    let audio_below = format!("/api/v1/volumes/{audio}/children");
    let code_below = format!("/api/v1/volumes/{code}/children");
    let new = json!({ "name": "imagenet", "group": llm });
    t.post(&audio_below, &alice_s, new.clone()).await.is(403);
    for id in [audio, code] {
        t.patch(
            &format!("/api/v1/volumes/{id}"),
            &team_admin,
            json!({ "child_policy": "everyone" }),
        )
        .await
        .ok();
    }

    // below an open place: anyone, for a group they speak for, with the place's template
    t.post(&audio_below, &bob_s, new.clone()).await.is(403);
    let made = t.post(&audio_below, &alice_s, new.clone()).await.is(201);
    assert_eq!(
        names(&made.body, "path"),
        [
            "Dataset/Audio/imagenet",
            "Dataset/Audio/imagenet/raw",
            "Dataset/Audio/imagenet/preprocessed"
        ]
    );
    let (top, raw, pre) = (
        made.body[0]["id"].as_i64().unwrap(),
        made.body[1]["id"].as_i64().unwrap(),
        made.body[2]["id"].as_i64().unwrap(),
    );
    assert_eq!(
        (made.body[0]["template"].clone(), made.body[0]["child_template"].clone()),
        (json!("dataset"), Value::Null)
    );
    assert_eq!(
        (
            made.body[2]["child_policy"].clone(),
            made.body[2]["child_owner"].clone()
        ),
        (json!("everyone"), json!("creator"))
    );
    // a name is taken once in its place, whoever asks (§10.3)
    t.post(&audio_below, &bob_s, json!({ "name": "imagenet", "group": vision }))
        .await
        .is(409);
    for bad in ["", ".hidden", "a/b", "..", " x"] {
        t.post(&audio_below, &bob_s, json!({ "name": bad, "group": vision }))
            .await
            .is(422);
    }
    let body = json!({ "name": "x", "group": vision, "template": "nope" });
    t.post(&audio_below, &bob_s, body).await.is(404);
    t.post(&audio_below, &bob_s, json!({ "name": "x" })).await.is(422);
    // no template where the place has none, or when asked for none
    let tools = t
        .post(&code_below, &bob_s, json!({ "name": "Audio Tools", "group": vision }))
        .await
        .is(201);
    assert_eq!(names(&tools.body, "path"), ["Code/Audio Tools"]);
    let plain = t
        .post(
            &audio_below,
            &bob_s,
            json!({ "name": "plain", "group": vision, "template": null }),
        )
        .await
        .is(201);
    assert_eq!(names(&plain.body, "path"), ["Dataset/Audio/plain"]);
    let weights = t
        .post(
            &code_below,
            &bob_s,
            json!({ "name": "w", "group": vision, "template": "models" }),
        )
        .await
        .is(201);
    assert_eq!(names(&weights.body, "path"), ["Code/w", "Code/w/adapters"]);
    for v in [&plain, &weights] {
        for id in v.body.as_array().unwrap().iter().rev() {
            t.delete(&format!("/api/v1/volumes/{}", id["id"]), &bob_s).await.is(202);
            t.work(team).await;
            t.post(&format!("/api/v1/volumes/{}/purge", id["id"]), &t.root, json!({}))
                .await
                .is(202);
            t.work(team).await;
        }
    }

    // below preprocessed everybody opens a volume of their own; below raw only managers
    let kid = t
        .post(
            &format!("/api/v1/volumes/{pre}/children"),
            &carol_s,
            json!({ "name": "carol-224px" }),
        )
        .await
        .is(201);
    let kid = kid.body[0].clone();
    assert_eq!(kid["path"], "Dataset/Audio/imagenet/preprocessed/carol-224px");
    assert_eq!(
        (kid["group_mode"].as_str(), kid["other_mode"].as_str()),
        (Some("rw"), Some("ro"))
    );
    let carol_group = kid["group_id"].as_i64().unwrap();
    assert_eq!(
        t.get(&format!("/api/v1/groups/{carol_group}"), &t.root).await.ok().body["name"],
        "carol"
    );
    let kid = kid["id"].as_i64().unwrap();
    t.post(
        &format!("/api/v1/volumes/{pre}/children"),
        &carol_s,
        json!({ "name": "carol-224px" }),
    )
    .await
    .is(409);
    t.post(
        &format!("/api/v1/volumes/{pre}/children"),
        &carol_s,
        json!({ "name": "x", "group": llm }),
    )
    .await
    .is(403);
    t.post(
        &format!("/api/v1/volumes/{raw}/children"),
        &carol_s,
        json!({ "name": "x", "group": carol_group }),
    )
    .await
    .is(403);
    t.post(
        &format!("/api/v1/volumes/{raw}/children"),
        &alice_s,
        json!({ "name": "2012", "group": llm, "other_mode": "none" }),
    )
    .await
    .is(201);
    let outsider = t.account("out").await;
    t.post(
        &format!("/api/v1/volumes/{pre}/children"),
        &outsider,
        json!({ "name": "x" }),
    )
    .await
    .is(403);

    // modes: other never above group; nothing unreachable (§10.2)
    let vol = format!("/api/v1/volumes/{top}");
    t.patch(&vol, &alice_s, json!({ "group_mode": "ro", "other_mode": "rw" }))
        .await
        .is(422);
    t.patch(&vol, &bob_s, json!({ "other_mode": "none" })).await.is(403);
    t.patch(
        &format!("/api/v1/volumes/{pre}"),
        &alice_s,
        json!({ "other_mode": "none" }),
    )
    .await
    .is(409);
    t.patch(&vol, &alice_s, json!({ "other_mode": "none" })).await.ok();
    // handing over takes both sides: alice owns llm-proj but not vision
    t.patch(&vol, &alice_s, json!({ "group": vision })).await.is(403);

    // what the node gets: every level, parents first, gid, modes, sticky where something is below
    let r = t.get("/sync/v1/nodes", &machine).await.ok();
    let nodes: NodesSnapshot = serde_json::from_value(r.body).unwrap();
    let etag = r.headers[ETAG].to_str().unwrap().to_string();
    t.get_if("/sync/v1/nodes", &machine, &etag).await.is(304);
    let st = &nodes.storages[0];
    assert_eq!(
        (st.nfs_host.as_str(), st.nfs_path.as_str()),
        ("10.0.0.7", "/mnt/MainPool/Storage")
    );
    let rows: Vec<_> = st
        .volumes
        .iter()
        .map(|v| (v.path.as_str(), v.gid, v.mode.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("Code", 6501, "3775"),
            ("Code/Audio Tools", 6503, "2775"),
            ("Dataset", 6501, "3775"),
            ("Dataset/Audio", 6501, "3775"),
            ("Dataset/Audio/imagenet", 6502, "3770"),
            ("Dataset/Audio/imagenet/preprocessed", 6502, "3775"),
            ("Dataset/Audio/imagenet/preprocessed/carol-224px", 5002, "2775"),
            ("Dataset/Audio/imagenet/raw", 6502, "3775"),
            ("Dataset/Audio/imagenet/raw/2012", 6502, "2770"),
        ]
    );
    assert_eq!(
        nodes.kmod_list().unwrap(),
        "6501 rw ro 10.0.0.7:/mnt/MainPool/Storage/Code\n\
         6503 rw ro 10.0.0.7:/mnt/MainPool/Storage/Code/Audio Tools\n\
         6501 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset\n\
         6501 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio\n\
         6502 rw none 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio/imagenet\n\
         6502 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio/imagenet/preprocessed\n\
         5002 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio/imagenet/preprocessed/carol-224px\n\
         6502 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio/imagenet/raw\n\
         6502 rw none 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio/imagenet/raw/2012\n\
         commit\n"
    );
    let req = Request::get("/sync/v1/nodes")
        .header(AUTHORIZATION, format!("Bearer {machine}"))
        .header(IF_NONE_MATCH, etag.clone())
        .body(Body::empty())
        .unwrap();
    t.send(req).await.is(304);

    // "my access": member → group mode, otherwise other mode
    let mine = |v: Value| -> Vec<(String, String)> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| {
                (
                    x["path"].as_str().unwrap().to_string(),
                    x["access"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    // the overview: only the volumes of my groups, whatever else I may read
    let seen = mine(t.get("/api/v1/me/volumes", &carol_s).await.ok().body);
    assert_eq!(
        seen,
        [(
            "Dataset/Audio/imagenet/preprocessed/carol-224px".to_string(),
            "rw".to_string()
        )]
    );
    let seen = mine(t.get("/api/v1/me/volumes", &alice_s).await.ok().body);
    assert_eq!(seen[0], ("Dataset/Audio/imagenet".to_string(), "rw".to_string()));
    assert_eq!(seen.len(), 4, "imagenet, preprocessed, raw, raw/2012");
    // everything else is looked at a level at a time, with what I may do in each
    let list = format!("/api/v1/storages/{storage}/volumes");
    let level = |v: Value| mine(v["items"].clone());
    let top = t.get(&list, &carol_s).await.ok();
    assert_eq!(
        level(top.body.clone()),
        [
            ("Code".to_string(), "ro".to_string()),
            ("Dataset".to_string(), "ro".to_string())
        ]
    );
    assert_eq!(
        (top.body["total"].clone(), top.body["items"][1]["child_count"].clone()),
        (json!(2), json!(1))
    );
    let below = level(t.get(&format!("{list}?parent={audio}"), &carol_s).await.ok().body);
    assert_eq!(below, [("Dataset/Audio/imagenet".to_string(), "none".to_string())]);
    let below = level(t.get(&format!("{list}?parent={audio}"), &alice_s).await.ok().body);
    assert_eq!(below, [("Dataset/Audio/imagenet".to_string(), "rw".to_string())]);
    // a search goes through every level: by name, by path, by group
    let found = |q: &str, who: &str| {
        let url = format!("{list}?q={q}");
        let who = who.to_string();
        let t = &t;
        async move { names(&t.get(&url, &who).await.ok().body["items"], "path") }
    };
    assert_eq!(
        found("CAROL", &alice_s).await,
        ["Dataset/Audio/imagenet/preprocessed/carol-224px"]
    );
    assert_eq!(found("vision", &alice_s).await, ["Code/Audio Tools"]);
    assert_eq!(found("100%25", &alice_s).await, Vec::<String>::new());
    let under = t.get(&format!("{list}?parent={dataset}&q=raw"), &alice_s).await.ok();
    assert_eq!(
        names(&under.body["items"], "path"),
        ["Dataset/Audio/imagenet/raw", "Dataset/Audio/imagenet/raw/2012"]
    );
    // only mine, and a page at a time
    let own = t.get(&format!("{list}?mine=1&q=a"), &carol_s).await.ok();
    assert_eq!(
        names(&own.body["items"], "path"),
        ["Dataset/Audio/imagenet/preprocessed/carol-224px"]
    );
    // hers to look after, though imagenet was closed to others above it since (§10.9)
    let carols = own.body["items"][0]["id"].as_i64().unwrap();
    t.get(&format!("/api/v1/volumes/{carols}"), &carol_s).await.ok();
    t.get(&format!("{list}?parent={pre}"), &carol_s).await.is(404);
    let page = t
        .get(&format!("{list}?q=imagenet&limit=2&offset=1"), &alice_s)
        .await
        .ok();
    assert_eq!(
        (page.body["total"].clone(), page.body["items"].as_array().unwrap().len()),
        (json!(5), 2)
    );
    assert_eq!(page.body["items"][0]["path"], "Dataset/Audio/imagenet/preprocessed");
    t.get(&format!("{list}?parent=999999"), &alice_s).await.is(404);
    t.get(&list, &outsider).await.is(403);
    // one volume: where it is in the tree, without the list of what is below; not for
    // carol, whom imagenet above it does not let in (§10.9)
    t.get(&format!("/api/v1/volumes/{pre}"), &carol_s).await.is(404);
    let one = t.get(&format!("/api/v1/volumes/{pre}"), &team_admin).await.ok();
    assert_eq!(names(&one.body["crumbs"], "name"), ["Dataset", "Audio", "imagenet"]);
    assert_eq!(
        (
            one.body["child_count"].clone(),
            one.body["access"].clone(),
            one.body["group"].clone()
        ),
        (json!(1), json!("ro"), json!("llm-proj"))
    );
    // pins: somebody else's volume kept on my overview
    let pin = format!("/api/v1/volumes/{}/pin", tools.body[0]["id"]);
    t.put(&pin, &outsider, json!({})).await.is(403);
    t.put(&pin, &carol_s, json!({})).await.is(204);
    t.put(&pin, &carol_s, json!({})).await.is(204);
    let seen = t.get("/api/v1/me/volumes", &carol_s).await.ok();
    assert_eq!(
        names(&seen.body, "path"),
        ["Code/Audio Tools", "Dataset/Audio/imagenet/preprocessed/carol-224px"]
    );
    assert_eq!(
        (seen.body[0]["pinned"].clone(), seen.body[0]["access"].clone()),
        (json!(true), json!("ro"))
    );
    assert_eq!(
        t.get(&format!("{list}?parent={code}"), &carol_s).await.ok().body["items"][0]["pinned"],
        true
    );
    t.delete(&pin, &carol_s).await.is(204);
    assert_eq!(
        t.get("/api/v1/me/volumes", &carol_s)
            .await
            .ok()
            .body
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // the groups I am in, without the team's whole list
    let mine_groups = t
        .get(&format!("/api/v1/teams/{team}/groups?mine=1"), &carol_s)
        .await
        .ok();
    assert_eq!(names(&mine_groups.body, "name"), ["team-everyone", "carol"]);

    // invariant 2: a group or user with live volumes cannot be deleted
    let r = t.delete(&format!("/api/v1/groups/{llm}"), &t.root).await.is(409);
    assert!(r.body["error"].as_str().unwrap().contains("Dataset/Audio/imagenet"));
    let users = format!("/api/v1/teams/{team}/users");
    let carol = t.get(&users, &t.root).await.ok().body[2]["id"].as_i64().unwrap();
    t.delete(&format!("{users}/{carol}"), &t.root).await.is(409);

    // archiving: what is below first; the record stays and keeps its group, the name stays
    // taken; an archived volume does not hold up deleting its group, it just loses it
    t.delete(&vol, &alice_s).await.is(409);
    for id in [kid, pre] {
        t.delete(&format!("/api/v1/volumes/{id}"), &t.root).await.is(202);
        // until the machine has moved it, it is where it was
        let v = t.get(&format!("/api/v1/volumes/{id}"), &t.root).await.ok();
        assert_eq!(v.body["archived_at"], Value::Null);
        t.work(team).await;
    }
    // in the trash now, measured, and the name is free
    let v = t.get(&format!("/api/v1/volumes/{pre}"), &t.root).await.ok();
    assert_eq!(
        (v.body["path"].clone(), v.body["trash_bytes"].clone()),
        (json!(format!(".trash/{pre}-preprocessed")), json!(4096))
    );
    let v = t.get(&format!("/api/v1/volumes/{kid}"), &t.root).await.ok();
    assert_eq!(v.body["group_id"], json!(carol_group));
    t.delete(&format!("{users}/{carol}"), &t.root).await.is(204);
    let v = t.get(&format!("/api/v1/volumes/{kid}"), &t.root).await.ok();
    assert_eq!(v.body["group_id"], Value::Null);
    t.post(
        &format!("/api/v1/volumes/{pre}/children"),
        &alice_s,
        json!({ "name": "late", "group": llm }),
    )
    .await
    .is(409);
    t.patch(
        &format!("/api/v1/volumes/{pre}"),
        &alice_s,
        json!({ "other_mode": "ro" }),
    )
    .await
    .is(409);
    let nodes: NodesSnapshot = serde_json::from_value(t.get("/sync/v1/nodes", &machine).await.ok().body).unwrap();
    // archived volumes are in the trash, not on the machines' list
    assert!(!nodes.storages[0]
        .volumes
        .iter()
        .any(|v| v.path.contains("preprocessed")));
    assert!(!nodes.kmod_list().unwrap().contains("preprocessed"));

    // restoring: the managers of its group; once that group is gone, a team admin names one
    let restore = |id: i64| format!("/api/v1/volumes/{id}/restore");
    t.post(&restore(kid), &t.root, json!({ "group": llm })).await.is(409); // its parent first
    t.post(&restore(pre), &bob_s, json!({})).await.is(403);
    let job = t.post(&restore(pre), &alice_s, json!({})).await.is(202);
    assert_eq!(job.body["target"], "Dataset/Audio/imagenet/preprocessed");
    t.post(&restore(pre), &alice_s, json!({})).await.is(409); // one job at a time
    t.work(team).await;
    let back = t.get(&format!("/api/v1/volumes/{pre}"), &t.root).await.ok();
    assert_eq!(
        (
            back.body["archived_at"].clone(),
            back.body["group_id"].clone(),
            back.body["path"].clone()
        ),
        (Value::Null, json!(llm), json!("Dataset/Audio/imagenet/preprocessed"))
    );
    t.post(&restore(pre), &alice_s, json!({})).await.is(409);
    t.post(&restore(kid), &alice_s, json!({ "group": llm })).await.is(403);
    t.post(&restore(kid), &t.root, json!({})).await.is(422);
    t.post(&restore(kid), &t.root, json!({ "group": llm })).await.is(202);
    t.work(team).await;
    let back = t.get(&format!("/api/v1/volumes/{kid}"), &t.root).await.ok();
    assert_eq!(back.body["group_id"], json!(llm));

    // invariant 3: a storage with live volumes stays, and so does its team
    t.delete(&format!("/api/v1/storages/{storage}"), &org_admin)
        .await
        .is(409);
    t.delete(&format!("/api/v1/teams/{team}?confirm=nlplab"), &t.root)
        .await
        .is(409);
    let _ = (alice, bob, top);
}

#[tokio::test]
async fn templates_are_rows() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    let org_admin = t.account("oa").await;
    t.put(
        &format!("/api/v1/orgs/{org}/admins"),
        &t.root,
        json!({ "accounts": ["oa"] }),
    )
    .await
    .ok();
    let (_, alice_s) = t.member(team, "alice").await;
    let spec = json!({ "key": "checkpoint", "name": "Checkpoint", "group_mode": "rw",
                       "subs": [{ "name": "runs", "group_mode": "rw",
                                  "subs": [{ "name": "best", "group_mode": "ro" }] }] });
    t.put("/api/v1/volume-templates/checkpoint", &alice_s, spec.clone())
        .await
        .is(403);
    t.put("/api/v1/volume-templates/other-key", &org_admin, spec.clone())
        .await
        .is(422);
    t.put("/api/v1/volume-templates/checkpoint", &org_admin, spec)
        .await
        .ok();
    let deep = (0..5).fold(
        json!([]),
        |subs, i| json!([{ "name": format!("l{i}"), "group_mode": "rw", "subs": subs }]),
    );
    for bad in [
        json!({ "key": "Bad", "name": "Bad", "group_mode": "rw" }),
        json!({ "key": "bad", "name": "", "group_mode": "rw" }),
        json!({ "key": "bad", "name": "Bad", "group_mode": "rw", "subs": [{ "name": "a/b", "group_mode": "rw" }] }),
        json!({ "key": "bad", "name": "Bad", "group_mode": "rw",
                "subs": [{ "name": "x", "group_mode": "rw" }, { "name": "x", "group_mode": "rw" }] }),
        json!({ "key": "bad", "name": "Bad", "group_mode": "rw", "subs": deep }),
    ] {
        t.put("/api/v1/volume-templates/bad", &org_admin, bad.clone())
            .await
            .is(422);
    }
    let list = t.get("/api/v1/volume-templates", &alice_s).await.ok();
    assert_eq!(names(&list.body, "key"), ["dataset", "models", "checkpoint"]);
    // nested volumes come with it, each inside the one above
    let tree = t.tree(team).await;
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice_s,
            json!({ "name": "proj" }),
        )
        .await
        .ok()
        .id();
    let made = t
        .post(
            &tree.code,
            &alice_s,
            json!({ "name": "ckpt", "group": proj, "template": "checkpoint" }),
        )
        .await
        .is(201);
    assert_eq!(
        names(&made.body, "path"),
        ["Code/ckpt", "Code/ckpt/runs", "Code/ckpt/runs/best"]
    );
    assert_eq!(made.body[2]["parent_id"], made.body[1]["id"]);
    assert_eq!(made.body[2]["group_mode"], "ro");
    // a default template that is deleted is no default any more
    t.patch(
        &format!("/api/v1/volumes/{}", made.body[0]["id"]),
        &alice_s,
        json!({ "child_template": "checkpoint", "child_policy": "members" }),
    )
    .await
    .ok();
    t.delete("/api/v1/volume-templates/checkpoint", &org_admin)
        .await
        .is(204);
    t.delete("/api/v1/volume-templates/checkpoint", &org_admin)
        .await
        .is(404);
    let made = t
        .post(
            &format!("/api/v1/volumes/{}/children", made.body[0]["id"]),
            &alice_s,
            json!({ "name": "later", "group": proj }),
        )
        .await
        .is(201);
    assert_eq!(names(&made.body, "path"), ["Code/ckpt/later"]);
    let _ = (tree.storage, tree.lab, tree.dataset, tree.audio);
}

// ---- SVC-08 -------------------------------------------------------------------------------

#[tokio::test]
async fn every_write_is_audited_without_secrets() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (alice, alice_s) = t.member(team, "alice").await;
    let team_admin = t.account("ta").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["ta"] }),
    )
    .await
    .ok();
    let users = format!("/api/v1/teams/{team}/users");
    t.put(
        &format!("{users}/{alice}/host-groups"),
        &team_admin,
        json!({ "host_groups": ["sudo"] }),
    )
    .await
    .ok();
    t.put(
        &format!("{users}/{alice}/password"),
        &team_admin,
        json!({ "password": "secret-reset-pw" }),
    )
    .await
    .is(204);
    let token = t.machine_token(team, "node01").await;

    let all = t.get("/api/v1/audit?limit=1000", &t.root).await.ok();
    let actions: Vec<_> = names(&all.body, "action");
    for expected in [
        "account.bootstrap_admin",
        "org.create",
        "team.create",
        "user.create",
        "account.create",
        "team.set_admins",
        "user.set_host_groups",
        "user.reset_password",
        "token.issue",
    ] {
        assert!(
            actions.contains(&expected.to_string()),
            "{expected} missing from {actions:?}"
        );
    }
    // who did it is recorded; passwords, hashes and tokens are not
    let row = all
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["action"] == "user.set_host_groups")
        .unwrap();
    assert_eq!(row["detail"], json!({ "before": [], "after": ["sudo"] }));
    assert_eq!(row["target"], "team:nlplab/user:alice");
    assert!(row["account_id"].is_i64());
    let text = all.body.to_string();
    for secret in ["secret-reset-pw", "alice-password", ROOT_PW, "$y$", &token[4..]] {
        assert!(!text.contains(secret), "{secret} is in the audit log");
    }

    // a team admin reads the rows of the team, a member reads none
    let own = t.get("/api/v1/audit", &team_admin).await.ok();
    assert!(!own.body.as_array().unwrap().is_empty());
    assert!(own.body.as_array().unwrap().iter().all(|r| r["team_id"] == team));
    t.get("/api/v1/audit", &alice_s).await.is(403);
    t.get(&format!("/api/v1/audit?team={team}"), &alice_s).await.is(403);
    // paging
    let first = t.get("/api/v1/audit?limit=2", &t.root).await.ok();
    let next = t
        .get(
            &format!("/api/v1/audit?limit=2&before={}", first.body[1]["id"]),
            &t.root,
        )
        .await
        .ok();
    assert!(next.body[0]["id"].as_i64() < first.body[1]["id"].as_i64());
}

// ---- DB-02 --------------------------------------------------------------------------------

#[tokio::test]
async fn one_writer_many_readers() {
    use portal_core::ports::Store;
    let path = std::env::temp_dir().join(format!("portal-test-{}.db", std::process::id()));
    let path_s = path.to_str().unwrap().to_string();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path_s}{suffix}"));
    }
    let t = T::with(Db::open(&path_s).unwrap()).await;
    let (_, team) = t.team().await;

    // a read connection cannot write, whatever the code asks for
    assert!(t.app.db.read(|s| s.org_insert("sneaky")).is_err());
    // a failed unit of work leaves nothing behind
    let r: Result<(), _> = t.app.db.write(|s| {
        s.org_insert("half")?;
        Err(portal_core::DomainError::Invalid("stop".into()))
    });
    assert!(r.is_err());
    assert_eq!(names(&t.get("/api/v1/orgs", &t.root).await.ok().body, "name"), ["ntu"]);

    // writers and readers at the same time: nobody sees SQLITE_BUSY
    let mut tasks = Vec::new();
    for n in 0..24u32 {
        let (router, root) = (t.router.clone(), t.root.clone());
        tasks.push(tokio::spawn(async move {
            let req = if n % 3 == 0 {
                Request::get(format!("/api/v1/teams/{team}/users"))
                    .header(AUTHORIZATION, format!("Bearer {root}"))
                    .body(Body::empty())
                    .unwrap()
            } else {
                Request::post(format!("/api/v1/teams/{team}/users"))
                    .header(AUTHORIZATION, format!("Bearer {root}"))
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "username": format!("user{n}"), "student_id": (5500 + n).to_string() }).to_string(),
                    ))
                    .unwrap()
            };
            router.oneshot(req).await.unwrap().status()
        }));
    }
    for task in tasks {
        assert!(task.await.unwrap().is_success());
    }
    let users = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok();
    let uids: std::collections::BTreeSet<i64> = users
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["uid"].as_i64().unwrap())
        .collect();
    assert_eq!(uids.len(), 16, "sixteen users, sixteen different uids");
    // each one got its student / employee id as uid (5500 + n, n not a multiple of 3)
    assert_eq!((*uids.first().unwrap(), *uids.last().unwrap()), (5501, 5523));
    drop(t);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path_s}{suffix}"));
    }
}

/// The page and its script come from this server with a policy that forbids inline code, and
/// the API carries what the page needs to decide which buttons to offer.
#[tokio::test]
async fn the_web_interface() {
    let t = T::new().await;
    for (path, kind) in [
        ("/", "text/html"),
        ("/assets/app.js", "text/javascript"),
        ("/assets/app.css", "text/css"),
    ] {
        let res = t
            .router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        let h = res.headers();
        assert!(h[CONTENT_TYPE].to_str().unwrap().starts_with(kind), "{path}");
        assert!(h["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("script-src 'self'"));
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h["x-frame-options"], "DENY");
    }
    let page = t
        .router
        .clone()
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = page.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8_lossy(&html);
    assert!(html.contains(r#"<script src="/assets/app.js" defer>"#));
    assert!(!html.contains("<script>"), "no inline script");

    // Team lists carry the ranges, for the overview of an org admin.
    let (org, team) = t.team().await;
    let teams = t.get(&format!("/api/v1/orgs/{org}/teams"), &t.root).await.ok().body;
    assert_eq!(teams[0]["uid_ranges"], json!([[5000, 5999]]));
    assert_eq!(teams[0]["gid_ranges"], json!([[6500, 6599]]));

    // /me names the groups the caller owns, runs and belongs to.
    let (_, alice) = t.member(team, "alice").await;
    let project = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice,
            json!({ "name": "speech" }),
        )
        .await
        .ok()
        .id();
    let me = t.get("/api/v1/me", &alice).await.ok().body;
    assert!(me["owner_of"].as_array().unwrap().contains(&json!(project)));
    assert!(me["member_of"].as_array().unwrap().contains(&json!(project)));
    assert_eq!(me["admin_of"], json!([]));

    // A volume lists its sub-volumes, a storage its volumes.
    let storage = t
        .post(
            &format!("/api/v1/teams/{team}/storages"),
            &t.root,
            json!({ "name": "nas07", "nfs_host": "10.0.0.7", "nfs_path": "/volume1/nas07" }),
        )
        .await
        .ok()
        .id();
    let volume = t
        .volume(
            &format!("/api/v1/storages/{storage}/volumes"),
            &t.root,
            json!({ "name": "Audio", "group": project, "template": "dataset" }),
        )
        .await;
    let v = t.get(&format!("/api/v1/volumes/{volume}"), &alice).await.ok().body;
    assert_eq!(v["child_count"], 2);
    let below = t
        .get(&format!("/api/v1/storages/{storage}/volumes?parent={volume}"), &alice)
        .await
        .ok()
        .body;
    assert_eq!(names(&below["items"], "name"), ["preprocessed", "raw"]);
    let s = t.get(&format!("/api/v1/storages/{storage}"), &alice).await.ok().body;
    assert_eq!(
        (s["volume_count"].clone(), s["archived_count"].clone()),
        (json!(3), json!(0))
    );
    assert_eq!(s["child_policy"], "managers");
}

// ---- bulk import (DESIGN §5) ------------------------------------------------------------

/// `openssl passwd -6 -salt saltsalt password`
const SHA512_PASSWORD: &str =
    "$6$saltsalt$qFmFH.bQmmtXzyBY0s9v7Oicd2z4XSIecDzlB5KiA2/jctKu9YterLp8wwnSq.qc.eoxqOmSuNp2xS0ktL3nh/";

impl T {
    async fn preview(&self, team: i64, input: Value) -> Value {
        self.post(&format!("/api/v1/teams/{team}/import/preview"), &self.root, input)
            .await
            .ok()
            .body
    }

    /// Commits `input` with the given decisions; `None` takes every item's default action.
    async fn commit(&self, team: i64, input: Value, decisions: Option<Vec<(&str, &str)>>) -> Reply {
        let plan = self.preview(team, input.clone()).await;
        let decisions: Vec<Value> = match decisions {
            Some(d) => d.into_iter().map(|(id, a)| json!({ "id": id, "action": a })).collect(),
            None => plan["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| i["selectable"] == json!(true))
                .map(|i| json!({ "id": i["id"], "action": i["action"] }))
                .collect(),
        };
        self.post(
            &format!("/api/v1/teams/{team}/import/commit"),
            &self.root,
            json!({ "input": input, "plan_digest": plan["plan_digest"], "decisions": decisions }),
        )
        .await
    }
}

fn item<'a>(plan: &'a Value, id: &str) -> &'a Value {
    plan["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(id))
        .unwrap_or_else(|| panic!("no item {id} in {plan}"))
}

/// The old roster took uids from the student id column; rows that share a uid exclude each
/// other, and a capitalised username is lowered but keeps its home (§5.4).
#[tokio::test]
async fn import_sheet_with_uid_column() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let sheet = "Username\tYour Name\tYour Student ID\n\
                 Alyson\tA\t5100\n\
                 carol\tC\t\n\
                 dave\tD\t5100\n\
                 erin\tE\t5101\n\
                 erin\tE2\t5102\n";
    let input =
        json!({ "source": "sheet", "sheet": sheet, "uid_column": "Your Student ID", "target": "account_and_user" });
    let plan = t.preview(team, input.clone()).await;
    assert_eq!(
        item(&plan, "sheet:3")["classification"],
        "invalid",
        "no uid, not created"
    );
    assert_eq!(item(&plan, "sheet:4")["action"], "skip");
    assert_eq!(item(&plan, "sheet:4")["exclusive_with"], json!(["sheet:2"]));

    // Two rows of one uid cannot both be created.
    let both = t
        .commit(
            team,
            input.clone(),
            Some(vec![("sheet:2", "create"), ("sheet:4", "create")]),
        )
        .await
        .is(422);
    assert!(
        both.body["error"].as_str().unwrap().contains("choose one"),
        "{}",
        both.body
    );

    // dave instead of Alyson, and the second erin row.
    let done = t
        .commit(team, input, Some(vec![("sheet:4", "create"), ("sheet:6", "create")]))
        .await
        .ok()
        .body;
    assert_eq!(done["created_users"], json!(["dave", "erin"]));
    let users = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok().body;
    let find = |name: &str| {
        users
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["username"] == name)
            .cloned()
    };
    assert_eq!(find("dave").unwrap()["uid"], 5100);
    assert_eq!(find("erin").unwrap()["uid"], 5102);
    assert_eq!(find("erin").unwrap()["full_name"], "E2");

    // Alyson on her own: lower-case username and login, home as she spelled it.
    let input = json!({ "source": "sheet", "sheet": "Username\tYour Student ID\nAlyson\t5103\n", "uid_column": "Your Student ID", "target": "account_and_user" });
    let done = t.commit(team, input, None).await.ok().body;
    assert_eq!(done["created_accounts"], json!(["alyson"]));
    let users = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok().body;
    let alyson = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "alyson")
        .unwrap();
    assert_eq!(
        (alyson["uid"].clone(), alyson["home"].clone()),
        (json!(5103), json!("/home/Alyson"))
    );

    // The old machine spells her with a capital too: her shadow line reaches the same user.
    let input = json!({
        "source": "posix",
        "passwd": "Alyson:x:5103:5103::/home/Alyson:/bin/bash\n",
        "shadow": format!("Alyson:{SHA512_PASSWORD}:20000:0:99999:7:::\n"),
        "group": "",
        "target": "account_and_user",
    });
    let plan = t.preview(team, input.clone()).await;
    assert_eq!(item(&plan, "passwd:1")["classification"], "conflict");
    t.commit(team, input, Some(vec![("passwd:1", "update_password")]))
        .await
        .ok();
    let users = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok().body;
    let alyson = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "alyson")
        .unwrap();
    assert_eq!(alyson["has_password"], true);
}

/// The roster sheet the lab kept by hand (Google Form), then the old machine's files: the
/// second paste fills in the passwords of the people the first one created (§5.6).
#[tokio::test]
async fn import_sheet_then_posix() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let sheet = "Username\tYour Name\tYour Student ID\tPhone number\tLine ID\tLine Display Name\tFacebook ID\tTelegram ID\tWhatsapp ID\t電子郵件地址\tNote\t時間戳記\n\
                 \thttps://forms.gle/example\t\t\t\t\t\t\t\t\t\t\n\
                 alice\t王小明\tR12922001\t0912345678\talice_l\t小明\t1000123\talice_t\t無\talice@example.edu\t碩二\t2023/7/13 下午 1:32:24\n\
                 bob\t陳大文\t\t\t\t\t\t\t\tbob@example.edu\t\t2023/7/14 上午 9:00:00\n";
    let input = json!({ "source": "sheet", "sheet": sheet, "target": "account_and_user" });
    let plan = t.preview(team, input.clone()).await;
    assert_eq!(item(&plan, "sheet:2")["classification"], "invalid");
    assert_eq!(item(&plan, "sheet:3")["uid"], 5000);
    assert_eq!(item(&plan, "sheet:3")["creates_account"], true);
    let done = t.commit(team, input, None).await.ok().body;
    assert_eq!(done["created_users"], json!(["alice", "bob"]));
    assert_eq!(done["created_accounts"], json!(["alice", "bob"]));

    let users = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok().body;
    let alice = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "alice")
        .unwrap();
    assert_eq!(alice["student_id"], "R12922001");
    assert_eq!(alice["extra"]["line_display_name"], "小明");
    assert_eq!(alice["extra"].get("whatsapp_id"), None, "無 means nothing");
    assert_eq!(alice["admin_extra"]["note"], "碩二");
    assert_eq!(alice["admin_extra"]["submitted_at"], "2023/7/13 下午 1:32:24");
    assert_eq!(alice["has_password"], false);
    assert_eq!(alice["locked"], false, "no password is not locked");

    // The old machine: alice had uid 5001 there, bob's account is locked on it.
    let passwd = "root:x:0:0:root:/root:/bin/bash\n\
                  alice:x:5001:5001:Alice:/home/alice:/bin/bash\n\
                  bob:x:5002:5002::/home/bob:/bin/zsh\n\
                  carol:x:5003:5003:Carol:/home/carol:/bin/bash\n";
    let shadow = format!(
        "root:*:20000:0:99999:7:::\nalice:{SHA512_PASSWORD}:20659:0:99999:7:::\nbob:!{SHA512_PASSWORD}:20600:0:99999:7:::\ncarol:{SHA512_PASSWORD}:20000:0:99999:7:::\n"
    );
    let input =
        json!({ "source": "posix", "passwd": passwd, "shadow": shadow, "group": "", "target": "account_and_user" });
    let plan = t.preview(team, input.clone()).await;
    assert_eq!(item(&plan, "passwd:2")["classification"], "conflict");
    assert_eq!(item(&plan, "passwd:2")["action"], "skip", "never overwrite unasked");
    assert!(!plan.to_string().contains("saltsalt"), "no hash leaves the server");
    let done = t
        .commit(
            team,
            input,
            Some(vec![
                ("passwd:2", "update_all"),
                ("passwd:3", "update_password"),
                ("passwd:4", "create"),
            ]),
        )
        .await
        .is(422);
    // alice's old uid 5001 is bob's now: bob has to move as well, or nobody does.
    assert!(done.body["error"].as_str().unwrap().contains("bob"), "{}", done.body);
    let done = t
        .commit(
            team,
            json!({ "source": "posix", "passwd": passwd, "shadow": shadow, "group": "", "target": "account_and_user" }),
            Some(vec![
                ("passwd:2", "update_all"),
                ("passwd:3", "update_all"),
                ("passwd:4", "create"),
            ]),
        )
        .await
        .ok()
        .body;
    assert_eq!(done["created_users"], json!(["carol"]));
    assert_eq!(done["updated_users"], json!(["alice", "bob"]));

    let users = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok().body;
    let get = |name: &str| {
        users
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["username"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        (get("alice")["uid"].clone(), get("alice")["gid"].clone()),
        (json!(5001), json!(5001))
    );
    assert_eq!(get("alice")["full_name"], "王小明", "GECOS fills only an empty name");
    assert_eq!(get("bob")["locked"], true);
    assert_eq!(
        (get("bob")["uid"].clone(), get("bob")["shell"].clone()),
        (json!(5002), json!("/bin/zsh"))
    );
    // The account made from the sheet had no password; it now has alice's old one.
    t.login("alice", "password").await;
    t.login("carol", "password").await;

    let token = t.machine_token(team, "node").await;
    let snap = t.snapshot(&token).await;
    let alice = snap.users.iter().find(|u| u.username == "alice").unwrap();
    assert_eq!(alice.crypt_hash, SHA512_PASSWORD);
    assert_eq!(alice.password_changed_days, Some(20659));

    let audit = t.get("/api/v1/audit?limit=500", &t.root).await.ok().body.to_string();
    assert!(audit.contains("import.commit"));
    assert!(!audit.contains("saltsalt"), "no hash in the audit log");
}

#[tokio::test]
async fn import_posix_groups_swaps_and_stale_previews() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    for (name, uid) in [("ann", 5010), ("ben", 5011)] {
        t.post(
            &format!("/api/v1/teams/{team}/users"),
            &t.root,
            json!({ "username": name, "uid": uid }),
        )
        .await
        .ok();
    }
    // ann and ben swap uids; a new project group with members, one of them unknown.
    let passwd = "ann:x:5011:5011::/home/ann:/bin/bash\nben:x:5010:5010::/home/ben:/bin/bash\ncid:x:5012:6501::/home/cid:/bin/bash\n";
    let group = "speech:x:6501:ann,cid,nobody\ncid:x:5012:ann\n";
    let input = json!({ "source": "posix", "passwd": passwd, "shadow": "", "group": group, "target": "user_only" });
    let plan = t.preview(team, input.clone()).await;
    assert!(item(&plan, "passwd:1")["options"]
        .as_array()
        .unwrap()
        .contains(&json!("update_all")));

    // A preview goes stale when the team changes in between.
    let stale = plan["plan_digest"].clone();
    t.post(
        &format!("/api/v1/teams/{team}/users"),
        &t.root,
        json!({ "username": "dan" }),
    )
    .await
    .ok();
    t.post(
        &format!("/api/v1/teams/{team}/import/commit"),
        &t.root,
        json!({ "input": input, "plan_digest": stale, "decisions": [] }),
    )
    .await
    .is(409);

    // cid's primary group comes from the same batch; leaving it out is refused, whole batch.
    t.commit(team, input.clone(), Some(vec![("passwd:3", "create")]))
        .await
        .is(422);
    assert!(t
        .get(&format!("/api/v1/teams/{team}/users"), &t.root)
        .await
        .body
        .to_string()
        .find("\"cid\"")
        .is_none());

    let done = t
        .commit(
            team,
            input,
            Some(vec![
                ("passwd:1", "update_all"),
                ("passwd:2", "update_all"),
                ("passwd:3", "create"),
                ("group:1", "create"),
            ]),
        )
        .await
        .ok()
        .body;
    assert_eq!(done["created_groups"], json!(["speech"]));
    let token = t.machine_token(team, "node").await;
    let snap = t.snapshot(&token).await;
    let uid = |n: &str| snap.users.iter().find(|u| u.username == n).unwrap().uid;
    assert_eq!((uid("ann"), uid("ben")), (5011, 5010), "swapped through a free uid");
    let cid = snap.users.iter().find(|u| u.username == "cid").unwrap();
    assert_eq!(cid.gid, 6501);
    let members = |n: &str| snap.groups.iter().find(|g| g.name == n).unwrap().members.clone();
    assert_eq!(members("speech"), ["ann", "cid"], "unknown members are dropped");
    assert!(members("cid").is_empty(), "a user group has nobody but its user");
    assert!(item(&plan, "passwd:3")["problems"].to_string().contains("ann 不會加入"));

    // Only admins import.
    let (_, ann) = (0, t.account("someone").await);
    t.post(
        &format!("/api/v1/teams/{team}/import/preview"),
        &ann,
        json!({ "source": "sheet", "sheet": "Username\nx\n", "target": "user_only" }),
    )
    .await
    .is(403);
}

// ---- self-registration (DESIGN §2.7) ----------------------------------------------------

/// Each applicant's own student / employee id, inside the test team's uid range (5000-5999)
/// and clear of the uids that users get from 5000 up.
fn student_id_of(username: &str) -> String {
    let n = ["alice", "bob", "carol", "dave", "dave2", "erin", "bad"]
        .iter()
        .position(|u| *u == username)
        .unwrap_or(50);
    (5900 + n).to_string()
}

fn application(username: &str) -> Value {
    json!({
        "username": username, "password": format!("{username}-password"),
        "full_name": "林小艾", "student_id": student_id_of(username), "email": format!("{username}@example.edu"),
        "phone": "0912345678",
        "contacts": { "line_id": "l_id", "line_display_name": "小艾", "facebook_id": "1000", "telegram_id": "t", "whatsapp_id": "w" },
        "note": "碩一",
    })
}

#[tokio::test]
async fn registration_with_approval() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let url = format!("/api/v1/register/{team}");
    t.get(&url, "").await.is(404);
    t.post(&url, "", application("alice")).await.is(404);
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "registration_mode": "approval", "registration_code": "lab-2026" }),
    )
    .await
    .ok();
    let form = t.get(&url, "").await.ok().body;
    assert_eq!(
        (form["team"].clone(), form["code_required"].clone()),
        (json!("nlplab"), json!(true))
    );

    t.post(&url, "", application("alice")).await.is(422);
    let mut app = application("alice");
    app["code"] = json!("lab-2026");
    let r = t.post(&url, "", app.clone()).await.is(201);
    assert!(r.headers.get(SET_COOKIE).is_some(), "the new account is logged in");
    assert_eq!(r.body["request"]["status"], "pending");
    let id = r.body["request"]["id"].as_i64().unwrap();
    t.post(&url, "", app.clone()).await.is(409);
    let mut bad = application("bad");
    bad["code"] = json!("lab-2026");
    bad["contacts"] = json!({ "icq": "1" });
    t.post(&url, "", bad).await.is(422);

    // The applicant sees the request; no user yet.
    let alice = t.login("alice", "alice-password").await;
    let me = t.get("/api/v1/me", &alice).await.ok().body;
    assert_eq!(me["users"], json!([]));
    assert_eq!(me["registrations"][0]["status"], "pending");
    assert_eq!(me["registrations"][0]["team"], "nlplab");

    let queue = t
        .get(&format!("/api/v1/teams/{team}/registrations"), &t.root)
        .await
        .ok()
        .body;
    assert_eq!(queue[0]["detail"]["extra"]["line_display_name"], "小艾");
    t.get(&format!("/api/v1/teams/{team}/registrations"), &alice)
        .await
        .is(403);

    let ok = t
        .post(
            &format!("/api/v1/teams/{team}/registrations/{id}"),
            &t.root,
            json!({ "action": "approve", "username": "alice2", "uid": 5100 }),
        )
        .await
        .ok()
        .body;
    assert_eq!(
        (ok["username"].clone(), ok["uid"].clone()),
        (json!("alice2"), json!(5100))
    );
    t.post(
        &format!("/api/v1/teams/{team}/registrations/{id}"),
        &t.root,
        json!({ "action": "reject" }),
    )
    .await
    .is(409);

    let me = t.get("/api/v1/me", &alice).await.ok().body;
    let u = &me["users"][0];
    assert_eq!(u["username"], "alice2");
    assert_eq!(u["extra"]["whatsapp_id"], "w");
    assert_eq!(u["has_password"], true);
    let user = t
        .get(&format!("/api/v1/teams/{team}/users/{}", u["id"]), &t.root)
        .await
        .ok()
        .body;
    assert_eq!(user["admin_extra"]["note"], "碩一");
    assert!(user["admin_extra"]["submitted_at"].as_str().unwrap().ends_with("UTC"));

    // The password chosen when applying is the machine password.
    let token = t.machine_token(team, "node").await;
    let snap = t.snapshot(&token).await;
    assert!(snap
        .users
        .iter()
        .any(|u| u.username == "alice2" && u.crypt_hash.starts_with("$y$")));

    // A rejection keeps the account; somebody logged in applies without a password.
    let mut bob = application("bob");
    bob["code"] = json!("lab-2026");
    let id = t.post(&url, "", bob).await.is(201).body["request"]["id"]
        .as_i64()
        .unwrap();
    t.post(
        &format!("/api/v1/teams/{team}/registrations/{id}"),
        &t.root,
        json!({ "action": "reject", "reason": "不是本實驗室成員" }),
    )
    .await
    .ok();
    let bob = t.login("bob", "bob-password").await;
    let me = t.get("/api/v1/me", &bob).await.ok().body;
    assert_eq!(me["registrations"][0]["reason"], "不是本實驗室成員");
    let all = t
        .get(&format!("/api/v1/teams/{team}/registrations?status=all"), &t.root)
        .await
        .ok()
        .body;
    assert_eq!(all.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn registration_open_and_with_a_session() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "registration_mode": "open" }),
    )
    .await
    .ok();
    let url = format!("/api/v1/register/{team}");
    let r = t.post(&url, "", application("carol")).await.is(201).body;
    assert_eq!(r["request"]["status"], "approved");
    assert!(r["user_id"].is_i64());
    let carol = t.login("carol", "carol-password").await;
    assert_eq!(
        t.get("/api/v1/me", &carol).await.ok().body["users"][0]["username"],
        "carol"
    );

    // An existing account applies with its session: no password, login unchanged.
    let dave = t.account("dave-account").await;
    let mut app = application("dave");
    app.as_object_mut().unwrap().remove("password");
    let r = t.post(&url, &dave, app).await.is(201).body;
    assert_eq!(
        (r["new_account"].clone(), r["request"]["login"].clone()),
        (json!(false), json!("dave-account"))
    );
    t.post(&url, &dave, application("dave2")).await.is(409);

    // A username somebody has is refused before an account is made.
    t.post(&url, "", application("carol")).await.is(409);
    let mut missing = application("erin");
    missing["email"] = json!("");
    t.post(&url, "", missing).await.is(422);
    t.post(
        "/api/v1/auth/login",
        "",
        json!({ "login": "erin", "password": "erin-password" }),
    )
    .await
    .is(401);
}

/// A request through the proxy, which names the client in `X-Forwarded-For`.
fn via_proxy(forwarded: &str, method: &str, path: &str, token: &str, body: Value) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("x-forwarded-for", forwarded);
    if !token.is_empty() {
        req = req.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        req = req.header(CONTENT_TYPE, "application/json");
        Body::from(body.to_string())
    };
    req.body(body).unwrap()
}

/// §8 (v0.30): from outside the trusted networks, the page and the registration form only.
#[tokio::test]
async fn outside_the_trusted_networks_only_registration() {
    let settings = Settings {
        secure_cookies: true,
        trust_proxy: true,
        trusted: Networks::parse("10.0.0.0/8").unwrap(),
        public_url: None,
        passkeys: None,
    };
    let t = T::with_settings(Db::memory(), settings).await;
    let (_, team) = t.team().await;
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "registration_mode": "approval" }),
    )
    .await
    .ok();
    let url = format!("/api/v1/register/{team}");
    let (out, inside) = ("198.51.100.7", "10.0.0.7");
    let none = Value::Null;

    // The page and the form; the form says the applicant is outside.
    let page = t.send(via_proxy(out, "GET", "/", "", none.clone())).await.ok();
    assert!(page.text.contains("app.js"));
    t.send(via_proxy(out, "GET", "/assets/app.js", "", none.clone()))
        .await
        .ok();
    let form = t.send(via_proxy(out, "GET", &url, "", none.clone())).await.ok().body;
    assert_eq!(form["trusted_network"], false);
    let form = t.send(via_proxy(inside, "GET", &url, "", none.clone())).await.ok().body;
    assert_eq!(form["trusted_network"], true);

    // Applying makes the account and the request, but no session.
    let r = t
        .send(via_proxy(out, "POST", &url, "", application("alice")))
        .await
        .is(201);
    assert!(r.headers.get(SET_COOKIE).is_none(), "no session outside");
    assert_eq!(r.body["request"]["status"], "pending");

    // Nothing else: not signing in, not the API with a session, not the machines.
    let login = json!({ "login": "alice", "password": "alice-password" });
    let r = t
        .send(via_proxy(out, "POST", "/api/v1/auth/login", "", login.clone()))
        .await
        .is(403);
    assert_eq!(r.body["outside"], true);
    t.send(via_proxy(out, "GET", "/api/v1/me", &t.root, none.clone()))
        .await
        .is(403);
    t.send(via_proxy(out, "GET", "/sync/v1/snapshot", "x", none.clone()))
        .await
        .is(403);
    t.send(via_proxy(out, "GET", "/install", "", none.clone()))
        .await
        .is(403);
    t.send(via_proxy(out, "GET", "/healthz", "", none.clone()))
        .await
        .is(403);
    // What the client itself wrote in front of the proxy's entry does not count.
    let claims = format!("{inside}, {out}");
    t.send(via_proxy(&claims, "POST", "/api/v1/auth/login", "", login.clone()))
        .await
        .is(403);

    // Inside, the applicant signs in and follows the request.
    let r = t
        .send(via_proxy(inside, "POST", "/api/v1/auth/login", "", login))
        .await
        .ok();
    let alice = r.body["token"].as_str().unwrap().to_string();
    let me = t.get("/api/v1/me", &alice).await.ok().body;
    assert_eq!(me["registrations"][0]["status"], "pending");
    // Outside, a session is not used to apply either: this is a new account of its own.
    let r = t
        .send(via_proxy(out, "POST", &url, &alice, application("alice2")))
        .await
        .is(201);
    assert_eq!(r.body["new_account"], true);
}

/// §5.6: roster first then the old machine's files, or the other way round, ends in the
/// same users (IMP-07).
#[tokio::test]
async fn import_orders_agree() {
    let t = T::new().await;
    let org = t
        .post("/api/v1/orgs", &t.root, json!({ "name": "lab" }))
        .await
        .ok()
        .id();
    let mut teams = Vec::new();
    for name in ["first", "second"] {
        teams.push(
            t.post(
                &format!("/api/v1/orgs/{org}/teams"),
                &t.root,
                json!({ "name": name, "uid_ranges": [[5000, 5999]], "gid_ranges": [[6500, 6599]] }),
            )
            .await
            .ok()
            .id(),
        );
    }
    let sheet = json!({ "source": "sheet", "target": "user_only",
        "sheet": "Username\tYour Name\tLine ID\tNote\nann\t安\tann_l\t博一\nben\t班\t\t\n" });
    let posix = json!({ "source": "posix", "target": "user_only", "group": "",
        "passwd": "ann:x:5007:5007:Ann:/home/ann:/bin/bash\nben:x:5008:5008:Ben:/home/ben:/bin/zsh\n",
        "shadow": format!("ann:{SHA512_PASSWORD}:20000:0:99999:7:::\nben:{SHA512_PASSWORD}:20001:0:99999:7:::\n") });

    // Roster, then files with update_all (the uids go back to the old machine's).
    t.commit(teams[0], sheet.clone(), None).await.ok();
    t.commit(
        teams[0],
        posix.clone(),
        Some(vec![("passwd:1", "update_all"), ("passwd:2", "update_all")]),
    )
    .await
    .ok();
    // Files, then roster with update.
    t.commit(teams[1], posix, None).await.ok();
    t.commit(
        teams[1],
        sheet,
        Some(vec![("sheet:2", "update"), ("sheet:3", "update")]),
    )
    .await
    .ok();

    let users = |team: i64| {
        let t = &t;
        async move {
            let list = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok().body;
            list.as_array()
                .unwrap()
                .iter()
                .map(|u| {
                    json!([
                        u["username"],
                        u["uid"],
                        u["gid"],
                        u["home"],
                        u["shell"],
                        u["full_name"],
                        u["extra"],
                        u["admin_extra"],
                        u["has_password"],
                        u["locked"]
                    ])
                })
                .collect::<Vec<_>>()
        }
    };
    let (a, b) = (users(teams[0]).await, users(teams[1]).await);
    assert_eq!(a, b);
    assert_eq!(a[0][1], 5007);
    assert_eq!(a[0][5], "安", "the roster's name wins over GECOS either way");
    assert_eq!(a[1][4], "/bin/zsh");
}

/// Bulk lock / unlock / delete / link on the user list: all or none.
#[tokio::test]
async fn bulk_user_actions() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let sheet = |names: &str| json!({ "source": "sheet", "sheet": format!("Username\tYour Name\n{names}"), "target": "user_only" });
    t.commit(team, sheet("ann\tAnn\nben\tBen\n"), None).await.ok();
    // dan's account outlives his user (§2.5): no password, no role, nobody on it.
    t.commit(
        team,
        json!({ "source": "sheet", "sheet": "Username\tYour Name\ndan\tDan\n", "target": "account_and_user" }),
        None,
    )
    .await
    .ok();
    let ids = |names: &'static [&'static str]| t.user_ids(team, names);
    let bulk = |action: &'static str, users: Vec<Value>| t.bulk(team, action, users);

    let r = bulk("lock", ids(&["ann", "ben"]).await).await.ok().body;
    assert_eq!(r["changed"], json!(["ann", "ben"]));
    let r = bulk("lock", ids(&["ann"]).await).await.ok().body;
    assert_eq!(r["changed"], json!([]), "already locked");
    let r = bulk("unlock", ids(&["ann", "ben"]).await).await.ok().body;
    assert_eq!(r["changed"], json!(["ann", "ben"]));

    bulk("delete", ids(&["dan"]).await).await.ok();
    t.commit(team, sheet("dan\tDan\n"), None).await.ok();
    // eve's left-over account has a password: somebody may be using it.
    t.post(
        &format!("/api/v1/teams/{team}/users"),
        &t.root,
        json!({ "username": "eve", "password": "eve-pass-123", "new_account": { "login": "eve", "display_name": "Eve" } }),
    )
    .await
    .ok();
    bulk("delete", ids(&["eve"]).await).await.ok();
    t.commit(team, sheet("eve\tEve\n"), None).await.ok();

    let refused = bulk("link", ids(&["ann", "dan", "eve"]).await).await.is(409);
    assert!(
        refused.body["error"].as_str().unwrap().contains("eve"),
        "{}",
        refused.body
    );
    let users = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok().body;
    assert!(
        users.as_array().unwrap().iter().all(|u| u["account_id"].is_null()),
        "nothing changed"
    );

    let r = bulk("link", ids(&["ann", "dan"]).await).await.ok().body;
    assert_eq!(r["changed"], json!(["ann", "dan"]));
    let users = t.get(&format!("/api/v1/teams/{team}/users"), &t.root).await.ok().body;
    let linked = users
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| !u["account_id"].is_null())
        .count();
    assert_eq!(linked, 2);
    let accounts = t.get("/api/v1/accounts", &t.root).await.ok().body;
    let dans = accounts
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["login"] == "dan")
        .count();
    assert_eq!(dans, 1, "dan's old account is reused, not duplicated");

    // Users of another team are not found.
    let other = t
        .post(
            "/api/v1/orgs/1/teams",
            &t.root,
            json!({ "name": "other", "uid_ranges": [[7000, 7999]], "gid_ranges": [[8000, 8099]] }),
        )
        .await
        .ok()
        .body["id"]
        .clone();
    let r = t
        .post(
            &format!("/api/v1/teams/{other}/users/bulk"),
            &t.root,
            json!({ "action": "lock", "users": ids(&["ann"]).await }),
        )
        .await;
    assert_eq!(r.status, 404, "{}", r.body);
}

impl T {
    async fn user_ids(&self, team: i64, names: &[&str]) -> Vec<Value> {
        let users = self
            .get(&format!("/api/v1/teams/{team}/users"), &self.root)
            .await
            .ok()
            .body;
        names
            .iter()
            .map(|n| {
                users
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|u| u["username"] == json!(n))
                    .unwrap()["id"]
                    .clone()
            })
            .collect()
    }

    async fn bulk(&self, team: i64, action: &str, users: Vec<Value>) -> Reply {
        self.post(
            &format!("/api/v1/teams/{team}/users/bulk"),
            &self.root,
            json!({ "action": action, "users": users }),
        )
        .await
    }
}

/// A project's visibility sets the other_mode its volumes start with and caps it; "read
/// only, members open their own volume below" works on a private project too (§10.2).
#[tokio::test]
async fn visibility_and_creating_below() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let (_, carol_s) = t.member(team, "carol").await;
    let tree = t.tree(team).await;
    let groups = format!("/api/v1/teams/{team}/groups");
    let modes = |body: &Value| -> Vec<(String, String)> {
        body.as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["path"].as_str().unwrap().to_string(),
                    v["other_mode"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };

    // public: others read and write
    let open = t
        .post(&groups, &alice_s, json!({ "name": "open", "visibility": "public" }))
        .await
        .ok();
    assert_eq!(open.body["visibility"], "public");
    let open = open.id();
    let made = t
        .post(&tree.audio, &alice_s, json!({ "name": "pub", "group": open }))
        .await
        .is(201);
    assert_eq!(
        modes(&made.body),
        [
            ("Dataset/Audio/pub".to_string(), "rw".to_string()),
            ("Dataset/Audio/pub/raw".into(), "rw".into()),
            ("Dataset/Audio/pub/preprocessed".into(), "rw".into()),
        ]
    );
    let pub_top = made.body[0]["id"].as_i64().unwrap();
    // what the template brings is never more open than the volume it is in
    let made = t
        .post(
            &tree.audio,
            &alice_s,
            json!({ "name": "shy", "group": open, "other_mode": "ro" }),
        )
        .await
        .is(201);
    assert!(modes(&made.body).iter().all(|(_, m)| m == "ro"), "{}", made.body);

    // private: nobody else; the template's "anyone may create below" becomes its members
    let closed = t
        .post(&groups, &alice_s, json!({ "name": "closed", "visibility": "private" }))
        .await
        .ok()
        .id();
    t.put(
        &format!("/api/v1/groups/{closed}/members"),
        &t.root,
        json!({ "users": ["alice", "bob"] }),
    )
    .await
    .ok();
    let made = t
        .post(&tree.audio, &alice_s, json!({ "name": "priv", "group": closed }))
        .await
        .is(201);
    assert!(modes(&made.body).iter().all(|(_, m)| m == "none"), "{}", made.body);
    let top = made.body[0]["id"].clone();
    assert_eq!(made.body[2]["child_policy"], "members");
    let vol = format!("/api/v1/volumes/{top}");
    let below = format!("{vol}/children");

    // read only, members open their own volume below
    let r = t
        .patch(
            &vol,
            &alice_s,
            json!({ "group_mode": "ro", "child_policy": "members", "child_owner": "creator" }),
        )
        .await
        .ok();
    assert_eq!(
        (
            r.body["group_mode"].clone(),
            r.body["child_policy"].clone(),
            r.body["child_owner"].clone()
        ),
        (json!("ro"), json!("members"), json!("creator"))
    );
    let mine = t.post(&below, &bob_s, json!({ "name": "bob-work" })).await.is(201);
    assert_eq!(
        (mine.body[0]["group_mode"].clone(), mine.body[0]["other_mode"].clone()),
        (json!("rw"), json!("none")),
        "bob's own user group, read-write, still private"
    );
    assert_ne!(mine.body[0]["group_id"], json!(closed));
    t.post(&below, &carol_s, json!({ "name": "carol" })).await.is(403);
    // a project of somebody outside could not be reached in there
    let carols = t.post(&groups, &carol_s, json!({ "name": "carols" })).await.ok().id();
    t.put(
        &format!("/api/v1/groups/{carols}/members"),
        &t.root,
        json!({ "users": ["carol", "bob"] }),
    )
    .await
    .ok();
    t.put(
        &format!("/api/v1/groups/{carols}/admins"),
        &carol_s,
        json!({ "users": ["bob"] }),
    )
    .await
    .ok();
    t.post(&below, &bob_s, json!({ "name": "theirs", "group": carols }))
        .await
        .is(422);
    // where the place says "a project's", somebody has to name the group
    t.patch(&vol, &alice_s, json!({ "child_owner": "project" })).await.ok();
    t.post(&below, &bob_s, json!({ "name": "again" })).await.is(422);
    t.patch(
        &vol,
        &alice_s,
        json!({ "child_policy": "managers", "child_owner": "creator" }),
    )
    .await
    .ok();
    t.post(&below, &bob_s, json!({ "name": "again" })).await.is(403);

    // nobody outside a private volume gets in, so "everyone" cannot create below it
    t.patch(&vol, &alice_s, json!({ "child_policy": "everyone" }))
        .await
        .is(422);
    // a private project stays private: others cannot be given access, not even read
    t.patch(&vol, &alice_s, json!({ "other_mode": "ro" })).await.is(422);
    t.post(
        &tree.audio,
        &alice_s,
        json!({ "name": "leak", "group": closed, "other_mode": "ro" }),
    )
    .await
    .is(422);

    // making a project private brings every volume of it down to none
    t.patch(
        &format!("/api/v1/volumes/{pub_top}"),
        &alice_s,
        json!({ "child_policy": "everyone" }),
    )
    .await
    .ok();
    t.patch(
        &format!("/api/v1/groups/{open}"),
        &alice_s,
        json!({ "visibility": "private" }),
    )
    .await
    .ok();
    let vols = t.get(&format!("/api/v1/groups/{open}/volumes"), &alice_s).await.ok();
    assert!(modes(&vols.body).iter().all(|(_, m)| m == "none"), "{}", vols.body);
    let v = t.get(&format!("/api/v1/volumes/{pub_top}"), &alice_s).await.ok();
    assert_eq!(v.body["child_policy"], "members", "others cannot get in any more");
    // but not while it would lock other groups out of what they keep below
    let r = t
        .patch(
            &format!("/api/v1/groups/{}", tree.lab),
            &t.root,
            json!({ "visibility": "private" }),
        )
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().contains("unreachable"), "{}", r.body);

    // the owner may change the visibility; a plain member may not
    t.patch(
        &format!("/api/v1/groups/{closed}"),
        &bob_s,
        json!({ "visibility": "public" }),
    )
    .await
    .is(403);
    let r = t
        .patch(
            &format!("/api/v1/groups/{closed}"),
            &alice_s,
            json!({ "visibility": "public_read" }),
        )
        .await
        .ok();
    assert_eq!(r.body["visibility"], "public_read");
    t.post(&groups, &alice_s, json!({ "name": "bad", "visibility": "secret" }))
        .await
        .is(422);
    let _ = (tree.storage, tree.dataset, tree.code);
}

/// A project made on the spot, what the admins of a group may do with its volumes, and
/// archive, restore, forget (§10.2, §10.4).
#[tokio::test]
async fn projects_on_the_spot_admins_restore_and_forget() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let (_, carol_s) = t.member(team, "carol").await;
    let tree = t.tree(team).await;

    // alice starts a project right where she creates its volume, and owns it
    let new = json!({ "name": "Llama 3.1",
                      "new_group": { "name": "llama-3-1", "display_name": "Llama 3.1", "visibility": "public_read" },
                      "template": "models" });
    let made = t.post(&tree.code, &alice_s, new.clone()).await.is(201);
    assert_eq!(names(&made.body, "path"), ["Code/Llama 3.1", "Code/Llama 3.1/adapters"]);
    let llama = made.body[0]["group_id"].as_i64().unwrap();
    let g = t.get(&format!("/api/v1/groups/{llama}"), &alice_s).await.ok();
    assert_eq!(
        (
            g.body["name"].clone(),
            g.body["display_name"].clone(),
            g.body["owner"].clone()
        ),
        (json!("llama-3-1"), json!("Llama 3.1"), json!("alice"))
    );
    assert_eq!(g.body["members"], json!(["alice"]));
    // nothing is left behind when the volume cannot be made
    t.post(&tree.code, &alice_s, new).await.is(409);
    t.post(
        &tree.code,
        &alice_s,
        json!({ "name": "x", "group": llama, "new_group": { "name": "both" } }),
    )
    .await
    .is(422);
    let taken = json!({ "name": "Llama 3.1", "new_group": { "name": "second-try" } });
    t.post(&tree.code, &alice_s, taken).await.is(409);
    let all = t.get(&format!("/api/v1/teams/{team}/groups"), &alice_s).await.ok();
    assert!(!names(&all.body, "name").contains(&"second-try".to_string()));
    let top = made.body[0]["id"].as_i64().unwrap();
    let adapters = made.body[1]["id"].as_i64().unwrap();
    let vol = format!("/api/v1/volumes/{top}");

    // everybody opens their own volume below adapters; it is theirs, not the project owner's
    let mine = t
        .post(
            &format!("/api/v1/volumes/{adapters}/children"),
            &carol_s,
            json!({ "name": "carol-lora" }),
        )
        .await
        .is(201);
    let cid = mine.body[0]["id"].as_i64().unwrap();
    assert_eq!(
        (mine.body[0]["group_mode"].clone(), mine.body[0]["other_mode"].clone()),
        (json!("rw"), json!("ro")),
        "carol's own user group, read-write"
    );
    t.delete(&format!("/api/v1/volumes/{cid}"), &alice_s).await.is(403);
    t.delete(&format!("/api/v1/volumes/{cid}"), &carol_s).await.is(202);
    // the name is taken until the machine has moved the directory into the trash
    t.post(
        &format!("/api/v1/volumes/{adapters}/children"),
        &carol_s,
        json!({ "name": "carol-lora" }),
    )
    .await
    .is(409);
    t.work(team).await;
    let restore = format!("/api/v1/volumes/{cid}/restore");
    t.post(&restore, &alice_s, json!({})).await.is(403);
    t.post(&restore, &carol_s, json!({})).await.is(202);
    t.work(team).await;
    let back = t.get(&format!("/api/v1/volumes/{cid}"), &carol_s).await.ok();
    assert_eq!(back.body["archived_at"], Value::Null);
    t.post(&restore, &carol_s, json!({})).await.is(409);
    // purging: only an archived volume, only by a team admin; the record goes with it
    let purge = format!("/api/v1/volumes/{cid}/purge");
    t.post(&purge, &t.root, json!({})).await.is(409);
    t.delete(&format!("/api/v1/volumes/{cid}"), &carol_s).await.is(202);
    t.work(team).await;
    t.post(&purge, &carol_s, json!({})).await.is(403);
    t.post(&purge, &t.root, json!({})).await.is(202);
    t.work(team).await;
    t.get(&format!("/api/v1/volumes/{cid}"), &t.root).await.is(404);
    t.post(
        &format!("/api/v1/volumes/{adapters}/children"),
        &carol_s,
        json!({ "name": "carol-lora" }),
    )
    .await
    .is(201);

    // an admin of the group does what its owner does with volumes, short of handing them over
    t.put(
        &format!("/api/v1/groups/{llama}/members"),
        &t.root,
        json!({ "users": ["alice", "bob", "carol"] }),
    )
    .await
    .ok();
    let more = json!({ "name": "Llama tools", "group": llama });
    t.post(&tree.code, &bob_s, more.clone()).await.is(403);
    t.put(
        &format!("/api/v1/groups/{llama}/admins"),
        &alice_s,
        json!({ "users": ["bob"] }),
    )
    .await
    .ok();
    t.post(&tree.code, &carol_s, more.clone()).await.is(403);
    let tools = t.volume(&tree.code, &bob_s, more).await;
    let tools = format!("/api/v1/volumes/{tools}");
    t.patch(&tools, &carol_s, json!({ "group_mode": "ro" })).await.is(403);
    let r = t
        .patch(&tools, &bob_s, json!({ "group_mode": "ro", "child_policy": "members" }))
        .await
        .ok();
    assert_eq!(r.body["child_policy"], "members");
    let bobs = t.get(&format!("/api/v1/teams/{team}/groups"), &bob_s).await.ok();
    let bobs = bobs
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["name"] == "bob")
        .unwrap()["id"]
        .clone();
    t.patch(&tools, &bob_s, json!({ "group": bobs })).await.is(403);
    t.post(
        &format!("{vol}/children"),
        &bob_s,
        json!({ "name": "notes", "group": llama }),
    )
    .await
    .is(201);
    t.delete(&tools, &bob_s).await.is(202);
    t.work(team).await;
    t.post(&format!("{tools}/restore"), &carol_s, json!({})).await.is(403);
    t.post(&format!("{tools}/restore"), &bob_s, json!({})).await.is(202);
    t.work(team).await;
    // giving an archived volume to another group is a team admin's
    t.delete(&tools, &bob_s).await.is(202);
    t.work(team).await;
    t.post(&format!("{tools}/restore"), &alice_s, json!({ "group": bobs }))
        .await
        .is(403);
    t.post(&format!("{tools}/restore"), &t.root, json!({ "group": bobs }))
        .await
        .is(202);
    t.work(team).await;
    let moved = t.get(&tools, &t.root).await.ok();
    assert_eq!(moved.body["group_id"], bobs);
    let _ = (tree.storage, tree.lab, tree.dataset, tree.audio);
}

/// Creating below is its own permission: writable is not enough, and "everyone" drops to
/// members when others can no longer get in (DESIGN §10.2).
#[tokio::test]
async fn creating_below_is_apart_from_write() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let tree = t.tree(team).await;
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice_s,
            json!({ "name": "proj" }),
        )
        .await
        .ok()
        .id();
    t.put(
        &format!("/api/v1/groups/{proj}/members"),
        &t.root,
        json!({ "users": ["alice", "bob"] }),
    )
    .await
    .ok();
    let made = t
        .post(&tree.code, &alice_s, json!({ "name": "Trainer", "group": proj }))
        .await
        .is(201);
    let top = made.body[0]["id"].as_i64().unwrap();
    let vol = format!("/api/v1/volumes/{top}");
    let child = format!("{vol}/children");
    assert_eq!(
        (made.body[0]["group_mode"].clone(), made.body[0]["child_policy"].clone()),
        (json!("rw"), json!("managers"))
    );

    // bob may write here, but only mkdir: no volume of his own without the box
    t.post(&child, &bob_s, json!({ "name": "bob-exp" })).await.is(403);
    t.patch(
        &vol,
        &alice_s,
        json!({ "child_policy": "members", "child_owner": "creator" }),
    )
    .await
    .ok();
    let c = t.post(&child, &bob_s, json!({ "name": "bob-exp" })).await.is(201);
    assert_ne!(c.body[0]["group_id"], json!(proj), "bob's own user group");
    // a member is not somebody who speaks for the project
    t.post(&child, &bob_s, json!({ "name": "for-proj", "group": proj }))
        .await
        .is(403);

    // everyone, then others lose their way in: back to members
    let r = t
        .patch(&vol, &alice_s, json!({ "child_policy": "everyone" }))
        .await
        .ok();
    assert_eq!(r.body["child_policy"], "everyone");
    let r = t.patch(&vol, &alice_s, json!({ "other_mode": "none" })).await.ok();
    assert_eq!(
        (r.body["child_policy"].clone(), r.body["child_owner"].clone()),
        (json!("members"), json!("creator"))
    );
    t.patch(&vol, &alice_s, json!({ "child_policy": "everyone" }))
        .await
        .is(422);
    // read only stays apart from it too
    let r = t
        .patch(
            &vol,
            &alice_s,
            json!({ "group_mode": "ro", "child_policy": "managers" }),
        )
        .await
        .ok();
    assert_eq!(r.body["child_policy"], "managers");
    let _ = (tree.storage, tree.lab, tree.dataset, tree.audio);
}

/// Jobs on the NAS (§10.8): who may ask for a repair or an import, one at a time per
/// volume, and the machine's side: claim, progress, cancel, finish.
#[tokio::test]
async fn volume_jobs() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let tree = t.tree(team).await;
    let machine = t.machine_token(team, "portal").await;
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice_s,
            json!({ "name": "proj" }),
        )
        .await
        .ok()
        .id();
    t.put(
        &format!("/api/v1/groups/{proj}/members"),
        &t.root,
        json!({ "users": ["alice", "bob"] }),
    )
    .await
    .ok();
    let vol = t
        .volume(&tree.code, &alice_s, json!({ "name": "Trainer", "group": proj }))
        .await;
    let jobs = format!("/api/v1/volumes/{vol}/jobs");
    let claim = "/sync/v1/jobs/claim";

    t.post(claim, &machine, json!({})).await.is(204);
    t.post(claim, &alice_s, json!({})).await.is(401);

    // a repair: the volume's managers; one job at a time
    t.post(&jobs, &bob_s, json!({ "kind": "repair" })).await.is(403);
    t.post(&jobs, &alice_s, json!({ "kind": "repair", "source": "/x" }))
        .await
        .is(422);
    let job = t.post(&jobs, &alice_s, json!({ "kind": "repair" })).await.is(201);
    assert_eq!(job.body["status"], "queued");
    let id = job.id();
    t.post(&jobs, &alice_s, json!({ "kind": "repair" })).await.is(409);
    // moving somebody's old directory in is a team admin's
    let old = json!({ "kind": "import", "source": "/mnt/old/trainer" });
    t.post(&jobs, &alice_s, old.clone()).await.is(403);
    t.post(&jobs, &t.root, old.clone()).await.is(409);

    // the machine takes it, and takes it again after a restart
    let order = t.post(claim, &machine, json!({})).await.ok();
    assert_eq!(
        (
            order.body["id"].clone(),
            order.body["kind"].clone(),
            order.body["path"].clone()
        ),
        (json!(id), json!("repair"), json!("Code/Trainer"))
    );
    assert_eq!(t.post(claim, &machine, json!({})).await.ok().body["id"], json!(id));
    let progress = format!("/sync/v1/jobs/{id}/progress");
    let ack = t
        .post(&progress, &machine, json!({ "scanned": 10, "changed": 4 }))
        .await
        .ok();
    assert_eq!(ack.body["cancel"], false);
    let seen = t.get(&jobs, &bob_s).await.ok();
    assert_eq!(
        (
            seen.body["jobs"][0]["status"].clone(),
            seen.body["jobs"][0]["scanned"].clone(),
            seen.body["jobs"][0]["changed"].clone()
        ),
        (json!("running"), json!(10), json!(4))
    );
    // somebody else's machine has no business with it
    let (_, other_team) = {
        let org = t
            .post("/api/v1/orgs", &t.root, json!({ "name": "other" }))
            .await
            .ok()
            .id();
        let team = t
            .post(
                &format!("/api/v1/orgs/{org}/teams"),
                &t.root,
                json!({ "name": "others", "uid_ranges": [[7000, 7099]], "gid_ranges": [[7500, 7599]] }),
            )
            .await
            .ok()
            .id();
        (org, team)
    };
    let stranger = t.machine_token(other_team, "elsewhere").await;
    t.post(&progress, &stranger, json!({ "scanned": 0, "changed": 0 }))
        .await
        .is(404);
    let second = t.machine_token(team, "node02").await;
    t.post(&progress, &second, json!({ "scanned": 0, "changed": 0 }))
        .await
        .is(409);
    t.post(claim, &second, json!({})).await.is(204);

    // stopping a running job: it hears so at its next report
    t.delete(&format!("/api/v1/jobs/{id}"), &bob_s).await.is(403);
    let r = t.delete(&format!("/api/v1/jobs/{id}"), &alice_s).await.ok();
    assert_eq!(
        (r.body["status"].clone(), r.body["cancel_requested"].clone()),
        (json!("running"), json!(true))
    );
    let ack = t
        .post(&progress, &machine, json!({ "scanned": 12, "changed": 5 }))
        .await
        .ok();
    assert_eq!(ack.body["cancel"], true);
    let finish = format!("/sync/v1/jobs/{id}/finish");
    t.post(
        &finish,
        &machine,
        json!({ "ok": false, "scanned": 12, "changed": 5, "message": "stopped on request" }),
    )
    .await
    .is(204);
    t.post(&finish, &machine, json!({ "ok": true, "scanned": 0, "changed": 0 }))
        .await
        .is(409);
    let seen = t.get(&jobs, &alice_s).await.ok();
    assert_eq!(seen.body["jobs"][0]["status"], "cancelled");
    t.delete(&format!("/api/v1/jobs/{id}"), &alice_s).await.is(409);

    // an import: only a directory outside the storage (it is /mnt/pool), spelled out
    for bad in [
        "old/trainer",
        "/",
        "/mnt",
        "/mnt/pool",
        "/mnt/pool/Code",
        "/mnt/old/../pool",
    ] {
        t.post(&jobs, &t.root, json!({ "kind": "import", "source": bad }))
            .await
            .is(422);
    }
    t.post(&jobs, &t.root, json!({ "kind": "import" })).await.is(422);
    let job = t
        .post(
            &jobs,
            &t.root,
            json!({ "kind": "import", "source": "/mnt/old//trainer/" }),
        )
        .await
        .is(201);
    assert_eq!(
        (job.body["source"].clone(), job.body["mode"].clone()),
        (json!("/mnt/old/trainer"), json!("contents"))
    );
    // a queued job is simply dropped
    let r = t.delete(&format!("/api/v1/jobs/{}", job.id()), &t.root).await.ok();
    assert_eq!(r.body["status"], "cancelled");
    t.post(claim, &machine, json!({})).await.is(204);
    let job = t
        .post(
            &jobs,
            &t.root,
            json!({ "kind": "import", "source": "/mnt/old/trainer", "mode": "folder" }),
        )
        .await
        .is(201);
    let order = t.post(claim, &second, json!({})).await.ok();
    assert_eq!(
        (order.body["source"].clone(), order.body["mode"].clone()),
        (json!("/mnt/old/trainer"), json!("folder"))
    );
    t.post(
        &format!("/sync/v1/jobs/{}/finish", job.id()),
        &second,
        json!({ "ok": false, "scanned": 1, "changed": 0, "problems": ["trainer: the volume already has this name"] }),
    )
    .await
    .is(204);
    let seen = t.get(&jobs, &alice_s).await.ok();
    assert_eq!(
        (
            seen.body["jobs"][0]["status"].clone(),
            seen.body["jobs"][0]["problems"][0].clone()
        ),
        (json!("failed"), json!("trainer: the volume already has this name"))
    );
    assert_eq!(seen.body["jobs"].as_array().unwrap().len(), 3);

    // mount points are a list of their own; one that covers no storage does nothing, and a
    // volume's managers move their own directories in once one covers the storage
    let mounts = format!("/api/v1/teams/{team}/mounts");
    let share = |path: &str| json!({ "nfs_host": "10.0.0.7", "nfs_path": path });
    t.post(&mounts, &alice_s, share("/mnt")).await.is(403);
    // not a team admin's either: it says what the portal's side mounts
    let team_admin = t.account("ta").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["ta"] }),
    )
    .await
    .ok();
    t.post(&mounts, &team_admin, share("/mnt")).await.is(403);
    for bad in ["mnt", "/mnt/../etc", "/"] {
        t.post(&mounts, &t.root, share(bad)).await.is(422);
    }
    t.post(&mounts, &t.root, json!({ "nfs_host": "nas07", "nfs_path": "/mnt" }))
        .await
        .is(422);
    // beside the storage, the storage itself, another NAS: allowed, and no use
    for idle in ["/elsewhere", "/mnt/pool", "/mnt/pool/Code"] {
        t.post(&mounts, &t.root, share(idle)).await.is(201);
    }
    t.post(&mounts, &t.root, json!({ "nfs_host": "10.0.0.8", "nfs_path": "/mnt" }))
        .await
        .is(201);
    let st = format!("/api/v1/storages/{}", tree.storage);
    assert_eq!(t.get(&st, &alice_s).await.ok().body["mount_path"], Value::Null);
    t.post(&jobs, &alice_s, old.clone()).await.is(403);
    let m = t.post(&mounts, &t.root, share("/mnt//")).await.is(201);
    assert_eq!(m.body["nfs_path"], "/mnt");
    t.post(&mounts, &t.root, share("/mnt")).await.is(409);
    assert_eq!(t.get(&mounts, &alice_s).await.ok().body.as_array().unwrap().len(), 5);
    assert_eq!(t.get(&st, &alice_s).await.ok().body["mount_path"], "/mnt");
    // machines get the list with the volumes, and hear of a change like of any other
    let nodes = t.get("/sync/v1/nodes", &machine).await.ok();
    let listed = nodes.body["mounts"].as_array().unwrap();
    assert_eq!(listed.len(), 5);
    assert!(listed.contains(&json!({ "nfs_host": "10.0.0.7", "nfs_path": "/mnt" })));
    let before = nodes.body["serial"].as_u64().unwrap();
    let extra = t.post(&mounts, &t.root, share("/srv")).await.is(201);
    let after = t.get("/sync/v1/nodes", &machine).await.ok().body["serial"]
        .as_u64()
        .unwrap();
    assert!(after > before);
    t.delete(&format!("/api/v1/mounts/{}", extra.id()), &t.root)
        .await
        .is(204);
    assert!(
        t.get("/sync/v1/nodes", &machine).await.ok().body["serial"]
            .as_u64()
            .unwrap()
            > after
    );
    t.post(&jobs, &bob_s, old.clone()).await.is(403);
    for bad in ["/elsewhere/trainer", "/mnt", "/mnt/pool/Code/x"] {
        t.post(&jobs, &alice_s, json!({ "kind": "import", "source": bad }))
            .await
            .is(422);
    }
    let mine = t.post(&jobs, &alice_s, old.clone()).await.is(201);
    let alice_uid = t.get("/api/v1/me", &alice_s).await.ok().body["users"][0]["uid"].clone();
    assert_eq!(mine.body["owner_uid"], alice_uid);
    let order = t.post(claim, &machine, json!({})).await.ok();
    assert_eq!(order.body["owner_uid"], alice_uid);
    t.delete(&format!("/api/v1/jobs/{}", mine.id()), &bob_s).await.is(403);
    t.delete(&format!("/api/v1/jobs/{}", mine.id()), &alice_s).await.ok();
    t.post(
        &format!("/sync/v1/jobs/{}/finish", mine.id()),
        &machine,
        json!({ "ok": false, "scanned": 0, "changed": 0 }),
    )
    .await
    .is(204);
    // a team admin is not held to that place, nor to their own directories
    let any = t
        .post(
            &jobs,
            &t.root,
            json!({ "kind": "import", "source": "/elsewhere/trainer" }),
        )
        .await
        .is(201);
    assert_eq!(any.body["owner_uid"], Value::Null);
    t.delete(&format!("/api/v1/jobs/{}", any.id()), &t.root).await.ok();
    // without the mount point it is the team admin's alone again
    t.delete(&format!("/api/v1/mounts/{}", m.id()), &alice_s).await.is(403);
    t.delete(&format!("/api/v1/mounts/{}", m.id()), &team_admin)
        .await
        .is(403);
    assert_eq!(t.get(&mounts, &team_admin).await.ok().body.as_array().unwrap().len(), 5);
    t.delete(&format!("/api/v1/mounts/{}", m.id()), &t.root).await.is(204);
    t.post(&jobs, &alice_s, old.clone()).await.is(403);

    // one job at a time: no archiving while a repair waits; an archived volume takes none
    let waiting = t.post(&jobs, &alice_s, json!({ "kind": "repair" })).await.is(201).id();
    t.delete(&format!("/api/v1/volumes/{vol}"), &alice_s).await.is(409);
    t.delete(&format!("/api/v1/jobs/{waiting}"), &alice_s).await.ok();
    t.delete(&format!("/api/v1/volumes/{vol}"), &alice_s).await.is(202);
    let order = t.post(claim, &machine, json!({})).await.ok();
    assert_eq!(
        (order.body["kind"].clone(), order.body["target"].clone()),
        (json!("archive"), json!(format!(".trash/{vol}-Trainer")))
    );
    t.post(
        &format!("/sync/v1/jobs/{}/finish", order.body["id"]),
        &machine,
        json!({ "ok": true, "scanned": 1, "changed": 1 }),
    )
    .await
    .is(204);
    // then it is measured
    let order = t.post(claim, &machine, json!({ "running": [] })).await.ok();
    assert_eq!(order.body["kind"], "measure");
    t.post(&jobs, &alice_s, json!({ "kind": "repair" })).await.is(409);
    let _ = (tree.storage, tree.lab, tree.dataset, tree.audio);
}

/// Looking into a directory of the NAS (§10.10): the page's question waits for the machine,
/// which is told whose eyes to look with; the portal adds what it knows about the entries.
#[tokio::test]
async fn file_listings_go_through_the_machine() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let tree = t.tree(team).await;
    let machine = t.machine_token(team, "portal").await;
    let outsider = t.account("out").await;
    let mount = t
        .post(
            &format!("/api/v1/teams/{team}/mounts"),
            &t.root,
            json!({ "nfs_host": "10.0.0.7", "nfs_path": "/mnt" }),
        )
        .await
        .is(201)
        .id();
    let files = format!("/api/v1/mounts/{mount}/files");

    // nobody to ask
    let r = t.get(&files, &alice_s).await.is(503);
    assert_eq!(r.body["code"], "offline");
    t.get(&files, &outsider).await.is(403);
    t.get(&format!("{files}?path=../etc"), &alice_s).await.is(422);
    t.post("/sync/v1/files/claim", &alice_s, json!({})).await.is(401);
    t.post("/sync/v1/files/claim", &machine, json!({})).await.is(204);

    // the machine waits; alice asks; the machine answers what it found
    let answer = |entries: Value| {
        let (t, machine) = (&t, machine.clone());
        async move {
            let order = t
                .post("/sync/v1/files/claim?wait=5", &machine, json!({}))
                .await
                .ok()
                .body;
            let reply = json!({ "entries": entries, "total": 7 });
            t.post(&format!("/sync/v1/files/{}", order["id"]), &machine, reply)
                .await
                .is(204);
            order
        }
    };
    let entry = |name: &str, kind: &str, uid: u64, gid: u64| json!({ "name": name, "kind": kind, "size": 3, "mtime": 1_700_000_000, "uid": uid, "gid": gid, "mode": 0o2775 });
    let dataset = format!("{files}?path=pool//Dataset/");
    let (seen, order) = tokio::join!(
        t.get(&dataset, &alice_s),
        answer(json!([
            entry("Audio", "dir", 0, 6501),
            entry("stray", "dir", 5000, 4321),
            entry("README", "file", 5000, 6501)
        ]))
    );
    assert_eq!(
        (
            order["nfs_host"].clone(),
            order["nfs_path"].clone(),
            order["uid"].clone()
        ),
        (json!("10.0.0.7"), json!("/mnt/pool/Dataset"), json!(5000))
    );
    assert!(order["gids"].as_array().unwrap().contains(&json!(5000)));
    let seen = seen.ok().body;
    assert_eq!(
        (
            seen["zone"].clone(),
            seen["path"].clone(),
            seen["storage"]["name"].clone(),
            seen["volume"]["name"].clone()
        ),
        (
            json!("managed"),
            json!("pool/Dataset"),
            json!("nas07"),
            json!("Dataset")
        )
    );
    assert_eq!(
        (seen["total"].clone(), seen["truncated"].clone()),
        (json!(7), json!(true))
    );
    let rows = seen["entries"].as_array().unwrap();
    // a volume, a plain directory beside it, a file; with the names behind the numbers
    assert_eq!(
        (
            rows[0]["volume"]["name"].clone(),
            rows[0]["volume"]["group_label"].clone(),
            rows[0]["group"].clone()
        ),
        (json!("Audio"), json!("lab-admin"), json!("lab-admin"))
    );
    assert_eq!(
        (
            rows[1]["volume"].clone(),
            rows[1]["owner"].clone(),
            rows[1]["group"].clone()
        ),
        (Value::Null, json!("alice"), Value::Null)
    );
    assert_eq!(rows[2].get("volume"), None);
    assert_eq!(
        (seen["me"]["uid"].clone(), seen["me"]["admin"].clone()),
        (json!(5000), json!(false))
    );

    // outside the storage nothing is managed, but the storage itself is pointed out; an
    // admin is not held to their own permissions
    let (seen, order) = tokio::join!(
        t.get(&files, &t.root),
        answer(json!([entry("old", "dir", 5000, 5000), entry("pool", "dir", 0, 0)]))
    );
    assert_eq!(
        (order["nfs_path"].clone(), order["uid"].clone()),
        (json!("/mnt"), Value::Null)
    );
    let seen = seen.ok().body;
    assert_eq!(
        (seen["zone"].clone(), seen["path"].clone(), seen["storage"].clone()),
        (json!("unmanaged"), json!(""), Value::Null)
    );
    assert_eq!(
        (
            seen["entries"][0]["storage"].clone(),
            seen["entries"][1]["storage"]["name"].clone()
        ),
        (Value::Null, json!("nas07"))
    );
    // what the machine could not list comes back as it said it
    let refused = async {
        let order = t
            .post("/sync/v1/files/claim?wait=5", &machine, json!({}))
            .await
            .ok()
            .body;
        let reply = json!({ "code": "denied", "message": "you may not list this directory" });
        t.post(&format!("/sync/v1/files/{}", order["id"]), &machine, reply)
            .await
            .is(204);
    };
    let old = format!("{files}?path=old");
    let (seen, ()) = tokio::join!(t.get(&old, &alice_s), refused);
    assert_eq!(seen.ok().body["code"], "denied");
    t.post("/sync/v1/files/424242", &machine, json!({})).await.is(204);

    // the places a project's volume goes: for the "import into a new volume" choice
    let open = t
        .get(&format!("/api/v1/storages/{}/volumes?open=1", tree.storage), &alice_s)
        .await
        .ok();
    assert_eq!(names(&open.body["items"], "path"), ["Code", "Dataset/Audio"]);

    // an import that is followed by a repair once it is done
    let vol = t
        .volume(
            &tree.code,
            &alice_s,
            json!({ "name": "Mine", "new_group": { "name": "mine" } }),
        )
        .await;
    let jobs = format!("/api/v1/volumes/{vol}/jobs");
    t.post(&jobs, &alice_s, json!({ "kind": "repair", "then_repair": true }))
        .await
        .is(422);
    let job = t
        .post(
            &jobs,
            &alice_s,
            json!({ "kind": "import", "source": "/mnt/old/mine", "then_repair": true }),
        )
        .await
        .is(201);
    assert_eq!(
        (job.body["then_repair"].clone(), job.body["owner_uid"].clone()),
        (json!(true), json!(5000))
    );
    let order = t.post("/sync/v1/jobs/claim", &machine, json!({})).await.ok();
    t.post(
        &format!("/sync/v1/jobs/{}/finish", order.body["id"]),
        &machine,
        json!({ "ok": true, "scanned": 2, "changed": 2 }),
    )
    .await
    .is(204);
    let list = t.get(&jobs, &alice_s).await.ok();
    assert_eq!(
        (
            list.body["jobs"][0]["kind"].clone(),
            list.body["jobs"][0]["status"].clone(),
            list.body["jobs"][1]["status"].clone()
        ),
        (json!("repair"), json!("queued"), json!("done"))
    );
    let _ = (tree.lab, tree.dataset, tree.audio);
}

/// Quotas per user and per project on the dataset behind a mount point (§10.11): who sets
/// what, what the machine is told, and what each person sees of what it reports.
#[tokio::test]
async fn quotas() {
    const GIB: u64 = 1 << 30;
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (alice, alice_s) = t.member(team, "alice").await;
    let (bob, bob_s) = t.member(team, "bob").await;
    let tree = t.tree(team).await;
    let machine = t.machine_token(team, "portal").await;
    let team_admin = t.account("ta").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["ta"] }),
    )
    .await
    .ok();
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice_s,
            json!({ "name": "proj", "quota": 50u64 << 30 }),
        )
        .await
        .ok()
        .id();
    let mount = t
        .post(
            &format!("/api/v1/teams/{team}/mounts"),
            &t.root,
            json!({ "nfs_host": "10.0.0.7", "nfs_path": "/mnt" }),
        )
        .await
        .is(201);
    assert_eq!(
        (
            mount.body["dataset"].clone(),
            mount.body["quota_mode"].clone(),
            mount.body["quota_user_default"].clone()
        ),
        (Value::Null, json!("observe"), Value::Null)
    );
    let q = format!("/api/v1/mounts/{}/quotas", mount.id());
    let orders = "/sync/v1/quotas";

    // nothing to do until the mount point names its dataset: the system admin's to say
    assert_eq!(t.get(orders, &machine).await.ok().body, json!([]));
    t.patch(&q, &team_admin, json!({ "dataset": "tank/DS" })).await.is(403);
    for bad in ["tank/DS; id", "/tank", "tank/../x"] {
        t.patch(&q, &t.root, json!({ "dataset": bad })).await.is(422);
    }
    t.patch(&q, &t.root, json!({ "dataset": " tank/DS " })).await.ok();
    // mode and defaults are the team admin's; nobody else's
    t.patch(&q, &alice_s, json!({ "user_default": 200 * GIB }))
        .await
        .is(403);
    t.patch(&q, &team_admin, json!({ "user_default": 5 })).await.is(422);
    let r = t
        .patch(&q, &team_admin, json!({ "user_default": 200 * GIB }))
        .await
        .ok();
    assert_eq!(
        (
            r.body["dataset"].clone(),
            r.body["quota_user_default"].clone(),
            r.body["quota_group_default"].clone()
        ),
        (json!("tank/DS"), json!(200 * GIB), Value::Null)
    );

    // a limit of their own for one project and one person
    t.put(
        &q,
        &alice_s,
        json!({ "kind": "group", "id": proj, "limit": 1024 * GIB }),
    )
    .await
    .is(403);
    t.put(
        &q,
        &team_admin,
        json!({ "kind": "group", "id": proj, "limit": 1024 * GIB }),
    )
    .await
    .is(204);
    t.put(&q, &team_admin, json!({ "kind": "user", "id": bob, "limit": null }))
        .await
        .is(204);
    t.put(&q, &team_admin, json!({ "kind": "user", "id": bob, "limit": 9 }))
        .await
        .is(422);
    t.put(&q, &team_admin, json!({ "kind": "user", "id": 424242, "limit": GIB }))
        .await
        .is(404);

    // what the machine is told: every user and every project, 0 for no limit; only looking
    let o = t.get(orders, &machine).await.ok().body;
    assert_eq!(
        (
            o[0]["dataset"].clone(),
            o[0]["nfs_host"].clone(),
            o[0]["enforce"].clone()
        ),
        (json!("tank/DS"), json!("10.0.0.7"), json!(false))
    );
    assert_eq!(
        o[0]["users"],
        json!([{ "id": 5000, "bytes": 200 * GIB }, { "id": 5001, "bytes": 0 }])
    );
    assert_eq!(
        o[0]["groups"],
        // lab-admin: the 1 TiB a project gets; proj asked for 50 GiB, but what was set for
        // it on this mount point goes first; team-everyone has no limit of its own
        json!([{ "id": 6501, "bytes": 1024 * GIB }, { "id": 6502, "bytes": 1024 * GIB }, { "id": 6500, "bytes": 0 }])
    );
    t.patch(&q, &team_admin, json!({ "mode": "enforce" })).await.ok();
    assert_eq!(t.get(orders, &machine).await.ok().body[0]["enforce"], true);
    t.get(orders, &alice_s).await.is(401);

    // what it reports back, and who sees which rows
    let report = json!({ "changed": 2, "rows": [
        { "kind": "user", "id": 5000, "used": 150 * GIB, "quota": 200 * GIB },
        { "kind": "user", "id": 5001, "used": 900 * GIB, "quota": 0 },
        { "kind": "group", "id": 6502, "used": 3 * GIB, "quota": 1024 * GIB } ] });
    t.post(&format!("/sync/v1/quotas/{}", mount.id()), &machine, report)
        .await
        .is(204);
    let all = t.get(&q, &team_admin).await.ok().body;
    assert_eq!(
        (all["all"].clone(), all["rows"].as_array().unwrap().len()),
        (json!(true), 5)
    );
    let row = |v: &Value, name: &str| {
        v["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(
        (
            row(&all, "bob")["limit"].clone(),
            row(&all, "bob")["own"].clone(),
            row(&all, "bob")["used"].clone()
        ),
        (Value::Null, json!(true), json!(900 * GIB))
    );
    assert_eq!(row(&all, "lab-admin")["used"], Value::Null, "nothing reported about it");
    assert!(all["mount"]["quota_seen_at"].is_number());
    // anybody else: of the users only themselves, and the groups the group list shows them
    let own = t.get(&q, &alice_s).await.ok().body;
    assert_eq!(own["all"], false);
    assert_eq!(
        names(&own["rows"], "name"),
        ["alice", "lab-admin", "proj", "team-everyone"]
    );
    assert_eq!(
        (
            row(&own, "alice")["limit"].clone(),
            row(&own, "alice")["own"].clone(),
            row(&own, "alice")["on_nas"].clone()
        ),
        (json!(200 * GIB), json!(false), json!(200 * GIB))
    );
    let mine = t.get("/api/v1/me/quotas", &bob_s).await.ok().body;
    assert_eq!(names(&mine[0]["rows"], "name"), ["bob", "team-everyone"]);
    // a round that failed keeps the numbers and says why
    t.post(
        &format!("/sync/v1/quotas/{}", mount.id()),
        &machine,
        json!({ "problem": "ssh: connection refused" }),
    )
    .await
    .is(204);
    let all = t.get(&q, &team_admin).await.ok().body;
    assert_eq!(
        (
            all["mount"]["quota_problem"].clone(),
            row(&all, "alice")["used"].clone()
        ),
        (json!("ssh: connection refused"), json!(150 * GIB))
    );

    // back to the default; and off means the machine is told nothing
    t.put(&q, &team_admin, json!({ "kind": "user", "id": bob }))
        .await
        .is(204);
    assert_eq!(
        t.get(orders, &machine).await.ok().body[0]["users"][1]["bytes"],
        json!(200 * GIB)
    );

    // what the quotas cover is the mount point's: a dataset of homes counts users, one of
    // managed storage counts groups, people's own groups among them (100 GiB each)
    let r = t
        .patch(&q, &team_admin, json!({ "users": false, "user_groups": true }))
        .await
        .ok();
    assert_eq!(
        (
            r.body["quota_users"].clone(),
            r.body["quota_projects"].clone(),
            r.body["quota_user_groups"].clone()
        ),
        (json!(false), json!(true), json!(true))
    );
    let o = t.get(orders, &machine).await.ok().body;
    assert_eq!(o[0]["users"], json!([]));
    let gids: Vec<(u64, u64)> = o[0]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["id"].as_u64().unwrap(), g["bytes"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        gids,
        [
            (5000, 100 * GIB),
            (5001, 100 * GIB),
            (6501, 1024 * GIB),
            (6502, 1024 * GIB),
            (6500, 0)
        ]
    );
    // a person sees the groups the group list shows them, people's own groups among them
    // (those are not private); a limit for a user here is refused
    let own = t.get(&q, &alice_s).await.ok().body;
    assert_eq!(
        names(&own["rows"], "name"),
        ["alice", "bob", "lab-admin", "proj", "team-everyone"]
    );
    assert_eq!(own["rows"][0]["personal"], true);
    let mine = t.get("/api/v1/me/quotas", &alice_s).await.ok().body;
    assert_eq!(
        names(&mine[0]["rows"], "name"),
        ["alice", "proj", "team-everyone"],
        "only their own"
    );
    t.put(&q, &team_admin, json!({ "kind": "user", "id": bob, "limit": GIB }))
        .await
        .is(404);
    t.patch(&q, &alice_s, json!({ "projects": false })).await.is(403);
    t.patch(&q, &team_admin, json!({ "projects": false, "user_groups": false }))
        .await
        .ok();
    assert_eq!(t.get(orders, &machine).await.ok().body[0]["groups"], json!([]));

    t.patch(&q, &team_admin, json!({ "mode": "off" })).await.ok();
    assert_eq!(t.get(orders, &machine).await.ok().body, json!([]));
    let _ = (alice, tree.storage, tree.lab, tree.dataset, tree.audio, tree.code);
}

/// A private project group (§2.9) is seen by whoever is in it and by those who look after the
/// team's groups; for anybody else it is not there: not on the list, not by id, not its
/// volumes, not on the usage page (§10.11), which also shows each dataset as a whole.
#[tokio::test]
async fn private_groups_and_usage() {
    const GIB: u64 = 1 << 30;
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let _tree = t.tree(team).await;
    let machine = t.machine_token(team, "portal").await;
    let rev = t.account("rev").await;
    t.put(
        &format!("/api/v1/teams/{team}/roles/reviewer"),
        &t.root,
        json!({ "accounts": ["rev"] }),
    )
    .await
    .ok();
    let groups = format!("/api/v1/teams/{team}/groups");
    let secret = t
        .post(&groups, &alice_s, json!({ "name": "secret", "visibility": "private" }))
        .await
        .ok()
        .id();
    t.post(&groups, &alice_s, json!({ "name": "open" })).await.ok();
    let sees = |v: &Value, name: &str| names(v, "name").iter().any(|n| n == name);

    // alice is in it; bob is not; the reviewer and the system admin see every group
    let list = t.get(&groups, &bob_s).await.ok().body;
    assert!(sees(&list, "open") && sees(&list, "lab-admin") && !sees(&list, "secret"));
    for who in [&alice_s, &rev, &t.root] {
        assert!(sees(&t.get(&groups, who).await.ok().body, "secret"));
        t.get(&format!("/api/v1/groups/{secret}"), who).await.ok();
    }
    t.get(&format!("/api/v1/groups/{secret}"), &bob_s).await.is(404);
    t.get(&format!("/api/v1/groups/{secret}/volumes"), &bob_s).await.is(404);

    // the usage page: every mount point, the measured ones with the dataset as a whole
    let mounts = format!("/api/v1/teams/{team}/mounts");
    let m = t
        .post(&mounts, &t.root, json!({ "nfs_host": "10.0.0.7", "nfs_path": "/mnt" }))
        .await
        .is(201)
        .id();
    t.post(
        &mounts,
        &t.root,
        json!({ "nfs_host": "10.0.0.7", "nfs_path": "/other" }),
    )
    .await
    .is(201);
    t.patch(
        &format!("/api/v1/mounts/{m}/quotas"),
        &t.root,
        json!({ "dataset": "tank/DS", "users": false, "user_groups": true }),
    )
    .await
    .ok();
    let gid =
        |name: &str, list: &Value| list.as_array().unwrap().iter().find(|g| g["name"] == name).unwrap()["gid"].clone();
    let all = t.get(&groups, &t.root).await.ok().body;
    let report = json!({ "rows": [
        { "kind": "group", "id": gid("secret", &all), "used": 7 * GIB, "quota": 0 },
        { "kind": "group", "id": gid("open", &all), "used": 3 * GIB, "quota": 0 } ],
        "space": { "used": 900 * GIB, "available": 100 * GIB, "snapshots": 20 * GIB } });
    t.post(&format!("/sync/v1/quotas/{m}"), &machine, report).await.is(204);
    // the page lists mount points with how many rows each has and what they use together;
    // the rows come a page at a time, largest first
    let usage = format!("/api/v1/teams/{team}/usage");
    let u = t.get(&usage, &bob_s).await.ok().body;
    assert_eq!(u.as_array().unwrap().len(), 2);
    assert_eq!(
        u[0]["mount"]["space"],
        json!({ "used": 900 * GIB, "available": 100 * GIB, "snapshots": 20 * GIB })
    );
    // bob: lab-admin, open, team-everyone and his own group; alice's own group only when asked for
    assert_eq!(u[0]["groups"], json!({ "count": 4, "others": 1, "used": 3 * GIB }));
    assert_eq!(
        (u[1]["mount"]["space"].clone(), u[1]["groups"]["count"].clone()),
        (Value::Null, json!(0))
    );
    let rows = format!("/api/v1/mounts/{m}/usage/rows");
    let page = |who: &str, query: &str| {
        let (t, who, url) = (&t, who.to_string(), format!("{rows}?kind=group&{query}"));
        async move { t.get(&url, &who).await.ok().body }
    };
    assert_eq!(
        names(&page(&bob_s, "").await["rows"], "name"),
        ["open", "bob", "lab-admin", "team-everyone"]
    );
    assert_eq!(
        names(&page(&bob_s, "others=1").await["rows"], "name"),
        ["open", "alice", "bob", "lab-admin", "team-everyone"]
    );
    let p = page(&alice_s, "").await;
    assert_eq!(
        (
            p["total"].clone(),
            p["rows"][0]["name"].clone(),
            p["rows"][0]["used"].clone(),
            p["rows"][0]["private"].clone()
        ),
        (json!(5), json!("secret"), json!(7 * GIB), json!(true))
    );
    let p = page(&alice_s, "limit=1&offset=1").await;
    assert_eq!(
        (p["total"].clone(), names(&p["rows"], "name")),
        (json!(5), vec!["open".to_string()])
    );
    assert_eq!(names(&page(&alice_s, "q=SEC").await["rows"], "name"), ["secret"]);
    let open_gid = gid("open", &all);
    assert_eq!(
        names(&page(&alice_s, &format!("q={open_gid}")).await["rows"], "name"),
        ["open"]
    );
    assert_eq!(names(&page(&rev, "").await["rows"], "name")[0], "secret");
    // the settings ask how many are above a default
    assert_eq!(page(&t.root, &format!("above={}", GIB)).await["total"], json!(2));
    assert_eq!(page(&t.root, &format!("above={}", 5 * GIB)).await["total"], json!(1));

    // the project's own page: the group on every mount point that measures it
    let mine = format!("/api/v1/groups/{secret}/usage");
    let g = t.get(&mine, &alice_s).await.ok().body;
    assert_eq!(
        (
            g.as_array().unwrap().len(),
            g[0]["mount"]["id"].clone(),
            g[0]["row"]["used"].clone()
        ),
        (1, json!(m), json!(7 * GIB))
    );
    t.get(&mine, &bob_s).await.is(404);

    // once bob is in it, it is there for him too; nobody outside the team sees anything
    t.put(
        &format!("/api/v1/groups/{secret}/members"),
        &t.root,
        json!({ "users": ["alice", "bob"] }),
    )
    .await
    .ok();
    assert!(sees(&t.get(&groups, &bob_s).await.ok().body, "secret"));
    t.get(&format!("/api/v1/groups/{secret}/volumes"), &bob_s).await.ok();
    t.get(&mine, &bob_s).await.ok();
    assert_eq!(names(&page(&bob_s, "").await["rows"], "name")[0], "secret");
    let outsider = t.account("outsider").await;
    t.get(&usage, &outsider).await.is(403);
    t.get(&format!("{rows}?kind=group"), &outsider).await.is(403);
}

/// A group whose gid files on the NAS still have is not deleted (§2.5): the gid would be
/// free again, and the next project given it would own them. What its archived volumes
/// hold is out of reach in the trash and does not count.
#[tokio::test]
async fn group_delete_checks_nas_usage() {
    const GIB: u64 = 1 << 30;
    let t = T::new().await;
    let (_, team) = t.team().await;
    let tree = t.tree(team).await;
    let machine = t.machine_token(team, "portal").await;
    let m = t
        .post(
            &format!("/api/v1/teams/{team}/mounts"),
            &t.root,
            json!({ "nfs_host": "10.0.0.7", "nfs_path": "/mnt" }),
        )
        .await
        .is(201)
        .id();
    t.patch(
        &format!("/api/v1/mounts/{m}/quotas"),
        &t.root,
        json!({ "dataset": "tank/DS" }),
    )
    .await
    .ok();
    let groups = format!("/api/v1/teams/{team}/groups");
    let report = |gid: &Value, used: u64| json!({ "rows": [{ "kind": "group", "id": gid, "used": used, "quota": 0 }] });
    let quotas = format!("/sync/v1/quotas/{m}");

    // files left with its gid: refused, saying where and how much
    let g = t.post(&groups, &t.root, json!({ "name": "gone" })).await.ok();
    let (gone, gid) = (g.id(), g.body["gid"].clone());
    t.post(&quotas, &machine, report(&gid, 5 * GIB)).await.is(204);
    let r = t.delete(&format!("/api/v1/groups/{gone}"), &t.root).await.is(409);
    let error = r.body["error"].as_str().unwrap();
    assert!(error.contains("5.0 GB on 10.0.0.7:/mnt"), "{error}");
    // once the NAS no longer counts any, it goes
    t.post(&quotas, &machine, report(&gid, 0)).await.is(204);
    t.delete(&format!("/api/v1/groups/{gone}"), &t.root).await.is(204);

    // an archived volume's files do not hold it up; anything beyond them does
    let g = t.post(&groups, &t.root, json!({ "name": "kept" })).await.ok();
    let (kept, gid) = (g.id(), g.body["gid"].clone());
    let v = t
        .volume(
            &format!("/api/v1/storages/{}/volumes", tree.storage),
            &t.root,
            json!({ "name": "kept", "group": kept }),
        )
        .await;
    t.delete(&format!("/api/v1/volumes/{v}"), &t.root).await.is(202);
    t.work(team).await; // archived, and measured at 4096 bytes
    t.post(&quotas, &machine, report(&gid, 5 * GIB)).await.is(204);
    let r = t.delete(&format!("/api/v1/groups/{kept}"), &t.root).await.is(409);
    assert!(r.body["error"]
        .as_str()
        .unwrap()
        .contains("4.0 KB of it in its archived volumes"));
    t.post(&quotas, &machine, report(&gid, 4096 + 512)).await.is(204);
    t.delete(&format!("/api/v1/groups/{kept}"), &t.root).await.is(204);
}

/// Neither is a user whose uid, or whose own group's gid, files on the NAS still have: the
/// next user given the uid would own them, home folder and all (§2.5).
#[tokio::test]
async fn user_delete_checks_nas_usage() {
    const GIB: u64 = 1 << 30;
    let t = T::new().await;
    let (_, team) = t.team().await;
    let machine = t.machine_token(team, "portal").await;
    let m = t
        .post(
            &format!("/api/v1/teams/{team}/mounts"),
            &t.root,
            json!({ "nfs_host": "10.0.0.7", "nfs_path": "/mnt" }),
        )
        .await
        .is(201)
        .id();
    let settings = format!("/api/v1/mounts/{m}/quotas");
    t.patch(&settings, &t.root, json!({ "dataset": "tank/DS", "user_groups": true }))
        .await
        .ok();
    let quotas = format!("/sync/v1/quotas/{m}");
    let report = |uid: &Value, uid_used: u64, gid: &Value, gid_used: u64| {
        json!({ "rows": [{ "kind": "user", "id": uid, "used": uid_used, "quota": 0 },
                         { "kind": "group", "id": gid, "used": gid_used, "quota": 0 }] })
    };
    let (carol, _) = t.member(team, "carol").await;
    let u = t
        .get(&format!("/api/v1/teams/{team}/users/{carol}"), &t.root)
        .await
        .ok()
        .body;
    let (uid, gid) = (u["uid"].clone(), u["gid"].clone());
    let user = format!("/api/v1/teams/{team}/users/{carol}");

    // the uid's files, the home folder among them: refused, saying where and how much
    t.post(&quotas, &machine, report(&uid, 3 * GIB, &gid, 0)).await.is(204);
    let r = t.delete(&user, &t.root).await.is(409);
    let error = r.body["error"].as_str().unwrap();
    assert!(
        error.contains(&format!("uid {uid}: 3.0 GB on 10.0.0.7:/mnt")),
        "{error}"
    );
    assert!(error.contains("lock the user instead"), "{error}");
    // the same through the list, naming the user
    let r = t.bulk(team, "delete", vec![json!(carol)]).await.is(409);
    let error = r.body["error"].as_str().unwrap();
    assert!(error.contains("carol: files on the NAS"), "{error}");
    // files with only the own group's gid hold it up as well
    t.post(&quotas, &machine, report(&uid, 0, &gid, 2048)).await.is(204);
    let r = t.delete(&user, &t.root).await.is(409);
    let error = r.body["error"].as_str().unwrap();
    assert!(error.contains(&format!("gid {gid}: 2.0 KB")), "{error}");
    assert!(!error.contains("uid "), "{error}");
    // a mount point that does not read users or own groups cannot tell
    t.post(&quotas, &machine, report(&uid, 3 * GIB, &gid, 2048))
        .await
        .is(204);
    t.patch(&settings, &t.root, json!({ "users": false, "user_groups": false }))
        .await
        .ok();
    let (dave, _) = t.member(team, "dave").await;
    let d = t
        .get(&format!("/api/v1/teams/{team}/users/{dave}"), &t.root)
        .await
        .ok()
        .body;
    t.post(&quotas, &machine, report(&d["uid"], GIB, &d["gid"], GIB))
        .await
        .is(204);
    t.delete(&format!("/api/v1/teams/{team}/users/{dave}"), &t.root)
        .await
        .is(204);
    // once the NAS counts nothing, the user goes
    t.patch(&settings, &t.root, json!({ "users": true, "user_groups": true }))
        .await
        .ok();
    t.post(&quotas, &machine, report(&uid, 0, &gid, 0)).await.is(204);
    t.delete(&user, &t.root).await.is(204);
}

/// What a team tells its people about projects (§2.9): Markdown per language, written by
/// whoever looks after the team's groups, read by everybody in the team.
#[tokio::test]
async fn team_notes() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let notes = format!("/api/v1/teams/{team}/notes");
    t.put(&notes, &alice_s, json!({ "zh": "# 細則" })).await.is(403);
    t.put(&notes, &t.root, json!({ "fr": "non" })).await.is(422);
    t.put(&notes, &t.root, json!({ "zh": "x".repeat(20_001) }))
        .await
        .is(422);
    let r = t
        .put(
            &notes,
            &t.root,
            json!({ "zh": "  # 細則\r\n\n- 一  ", "en": "# Rules", }),
        )
        .await
        .ok();
    assert_eq!(r.body, json!({ "zh": "# 細則\n\n- 一", "en": "# Rules" }));
    let seen = t.get(&format!("/api/v1/teams/{team}"), &alice_s).await.ok().body;
    assert_eq!(seen["project_notes"]["en"], "# Rules");
    // an empty text takes a language away
    let r = t.put(&notes, &t.root, json!({ "zh": "# 細則", "en": " " })).await.ok();
    assert_eq!(r.body, json!({ "zh": "# 細則" }));
}

/// Roles and project groups that wait for approval (§2.9, §3.1): a reviewer decides without
/// being a team admin; a group that was not approved is not on the machines and gets no
/// volumes.
#[tokio::test]
async fn roles_and_group_approval() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let tree = t.tree(team).await;
    let machine = t.machine_token(team, "node01").await;
    let rev = t.account("rev").await;
    let groups = format!("/api/v1/teams/{team}/groups");

    // the roles there are; who holds them is the team admin's to say
    let roles = t.get("/api/v1/roles", &alice_s).await.ok().body;
    assert_eq!(names(&roles["roles"], "key"), ["auditor", "reviewer"]);
    assert_eq!(
        roles["roles"][1]["permissions"],
        json!(["registrations.decide", "groups.approve"])
    );
    assert!(roles["permissions"]
        .as_array()
        .unwrap()
        .contains(&json!("users.manage")));
    let held = format!("/api/v1/teams/{team}/roles");
    t.get(&held, &alice_s).await.is(403);
    t.put(&format!("{held}/reviewer"), &alice_s, json!({ "accounts": ["alice"] }))
        .await
        .is(403);
    t.put(&format!("{held}/nope"), &t.root, json!({ "accounts": ["rev"] }))
        .await
        .is(404);
    t.put(&format!("{held}/reviewer"), &t.root, json!({ "accounts": ["ghost"] }))
        .await
        .is(404);
    // an account that is nobody in the team sees nothing of it, until it has a role there
    t.get(&groups, &rev).await.is(403);
    t.put(
        &format!("{held}/reviewer"),
        &t.root,
        json!({ "accounts": ["rev", "rev"] }),
    )
    .await
    .ok();
    assert_eq!(
        t.get(&held, &t.root).await.ok().body,
        json!({ "auditor": [], "reviewer": ["rev"] })
    );
    let me = t.get("/api/v1/me", &rev).await.ok().body;
    assert_eq!(
        me["team_perms"][team.to_string()],
        json!(["groups.approve", "registrations.decide"])
    );
    t.get(&groups, &rev).await.ok();
    // and that is all a reviewer may do
    t.post(&groups, &rev, json!({ "name": "revs" })).await.is(403);
    t.post(
        &format!("/api/v1/teams/{team}/users"),
        &rev,
        json!({ "username": "sneak" }),
    )
    .await
    .is(403);
    t.put(&format!("{held}/auditor"), &rev, json!({ "accounts": ["rev"] }))
        .await
        .is(403);

    // without the switch a project is there at once
    let free = t.post(&groups, &alice_s, json!({ "name": "free" })).await.ok();
    assert_eq!(free.body["status"], "active");
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &alice_s,
        json!({ "group_approval": true }),
    )
    .await
    .is(403);
    let r = t
        .patch(
            &format!("/api/v1/teams/{team}"),
            &t.root,
            json!({ "group_approval": true }),
        )
        .await
        .ok();
    assert_eq!(r.body["group_approval"], true);

    // with it, somebody's own project is drafted and submitted; an admin's is there at once
    let r = t.post(&groups, &alice_s, json!({ "name": "asked" })).await.is(409);
    assert!(r.body["error"].as_str().unwrap().contains("submit it for review"));
    assert_eq!(
        t.post(&groups, &t.root, json!({ "name": "made" })).await.ok().body["status"],
        "active"
    );
    // nor a project made on the spot with a volume: nothing is left behind
    t.post(
        &tree.code,
        &alice_s,
        json!({ "name": "spot", "new_group": { "name": "spot" } }),
    )
    .await
    .is(409);
    assert!(!names(&t.get(&groups, &alice_s).await.ok().body, "name").contains(&"spot".to_string()));
    let drafts = format!("/api/v1/teams/{team}/drafts");
    let asked = t
        .post(&drafts, &alice_s, json!({ "name": "asked", "description": "ASR" }))
        .await
        .is(201)
        .id();
    let d = format!("/api/v1/drafts/{asked}");
    // a draft holds nothing: somebody else may want the same name, none of it is on the
    // machines, and nobody else sees it before it is submitted
    let twin = t.post(&drafts, &bob_s, json!({ "name": "asked" })).await.is(201).id();
    assert!(!t.snapshot(&machine).await.groups.iter().any(|g| g.name == "asked"));
    t.get(&d, &bob_s).await.is(404);
    t.get(&d, &rev).await.is(404);
    // its volumes are planned as its owner could create them: twice the same is refused,
    // and so is a place they may not create in
    let code: i64 = tree.code.split('/').nth(4).unwrap().parse().unwrap();
    let audio: i64 = tree.audio.split('/').nth(4).unwrap().parse().unwrap();
    let v = t
        .post(
            &format!("{d}/volumes"),
            &alice_s,
            json!({ "parent": code, "name": "early" }),
        )
        .await
        .ok();
    assert_eq!(v.body["volumes"][0]["path"], "Code/early");
    t.post(
        &format!("{d}/volumes"),
        &alice_s,
        json!({ "parent": code, "name": "early" }),
    )
    .await
    .is(409);
    t.post(
        &format!("{d}/volumes"),
        &alice_s,
        json!({ "parent": tree.dataset, "name": "x" }),
    )
    .await
    .is(409);
    t.post(
        &format!("{d}/volumes"),
        &alice_s,
        json!({ "parent": audio, "name": "shared" }),
    )
    .await
    .ok();
    // the twin plans the very same place, unseen
    let tw = format!("/api/v1/drafts/{twin}");
    t.post(
        &format!("{tw}/volumes"),
        &bob_s,
        json!({ "parent": audio, "name": "shared" }),
    )
    .await
    .ok();

    // here it is submitted, not created
    t.post(&format!("{d}/create"), &alice_s, json!({})).await.is(409);
    t.post(&format!("{d}/submit"), &bob_s, json!({})).await.is(404);
    let r = t.post(&format!("{d}/submit"), &alice_s, json!({})).await.ok();
    assert_eq!(r.body["status"], "submitted");
    t.post(&format!("{tw}/submit"), &bob_s, json!({})).await.ok();
    // waiting, it is not its owner's to change
    t.patch(&d, &alice_s, json!({ "description": "x" })).await.is(409);
    assert_eq!(names(&t.get(&drafts, &rev).await.ok().body, "name"), ["asked", "asked"]);

    // deciding: the reviewer or a team admin, not the owner and not anybody else
    let approve = format!("{d}/approve");
    t.post(&approve, &alice_s, json!({})).await.is(403);
    t.post(&approve, &bob_s, json!({})).await.is(403);
    let g = t.post(&approve, &rev, json!({})).await.ok();
    assert_eq!(
        (g.body["name"].clone(), g.body["status"].clone()),
        (json!("asked"), json!("active"))
    );
    // the draft became the project group, on the machines, with its volumes as alice's
    t.get(&d, &alice_s).await.is(404);
    assert!(t.snapshot(&machine).await.groups.iter().any(|g| g.name == "asked"));
    let vols = t
        .get(&format!("/api/v1/groups/{}/volumes", g.id()), &alice_s)
        .await
        .ok()
        .body;
    // (Audio's default template brings its folders along)
    assert_eq!(
        names(&vols, "path"),
        [
            "Code/early",
            "Dataset/Audio/shared",
            "Dataset/Audio/shared/preprocessed",
            "Dataset/Audio/shared/raw"
        ]
    );

    // the twin's name and place are taken now: approving it says so and changes nothing
    let r = t.post(&format!("{tw}/approve"), &rev, json!({})).await.is(409);
    assert!(r.body["error"].as_str().unwrap().contains("is taken"));
    let seen = t.get(&tw, &rev).await.ok().body;
    let codes: Vec<&str> = seen["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, ["name_taken", "volume_taken"]);
    assert_eq!(seen["problems"][1]["volume"], seen["volumes"][0]["id"]);
    // whoever decides may mend it, or send it back for its owner to
    t.patch(&tw, &rev, json!({ "name": "asked-too" })).await.ok();
    let r = t
        .post(
            &format!("{tw}/reject"),
            &rev,
            json!({ "reason": "  pick   another place " }),
        )
        .await
        .ok();
    assert_eq!(
        (r.body["status"].clone(), r.body["reason"].clone()),
        (json!("rejected"), json!("pick another place"))
    );
    let vid = seen["volumes"][0]["id"].as_i64().unwrap();
    t.patch(&format!("{tw}/volumes/{vid}"), &bob_s, json!({ "name": "bobs" }))
        .await
        .ok();
    assert_eq!(t.get(&tw, &bob_s).await.ok().body["problems"], json!([]));
    t.post(&format!("{tw}/submit"), &bob_s, json!({})).await.ok();
    let too = t.post(&format!("{tw}/approve"), &rev, json!({})).await.ok();
    assert_eq!(too.body["name"], "asked-too");

    // a project yet to be made is neither the group of the volume above nor a user group:
    // below a volume that lets nobody else in, it is refused when planned, and a place
    // that closes later is a problem before anybody approves
    let mine = t
        .volume(&tree.code, &bob_s, json!({ "name": "mine", "group": too.id() }))
        .await;
    let next = t.post(&drafts, &bob_s, json!({ "name": "next" })).await.is(201).id();
    let nd = format!("/api/v1/drafts/{next}");
    t.post(
        &format!("{nd}/volumes"),
        &bob_s,
        json!({ "parent": mine, "name": "early" }),
    )
    .await
    .ok();
    t.patch(
        &format!("/api/v1/volumes/{mine}"),
        &bob_s,
        json!({ "other_mode": "none" }),
    )
    .await
    .ok();
    let r = t
        .post(
            &format!("{nd}/volumes"),
            &bob_s,
            json!({ "parent": mine, "name": "late" }),
        )
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().contains("lets nobody else in"));
    let seen = t.get(&nd, &bob_s).await.ok().body;
    assert_eq!(seen["problems"][0]["code"], "closed_above");
    t.post(&format!("{nd}/submit"), &bob_s, json!({})).await.is(409);

    // a draft is its owner's to throw away
    let gone = t.post(&drafts, &bob_s, json!({ "name": "gone" })).await.is(201).id();
    t.delete(&format!("/api/v1/drafts/{gone}"), &alice_s).await.is(404);
    t.delete(&format!("/api/v1/drafts/{gone}"), &bob_s).await.is(204);
    // an active project is not its owner's to delete, as before
    t.delete(&format!("/api/v1/groups/{}", g.id()), &alice_s).await.is(403);

    // taking the role away takes the rights away
    t.put(&format!("{held}/reviewer"), &t.root, json!({ "accounts": [] }))
        .await
        .ok();
    t.get(&groups, &rev).await.is(403);
    let _ = (tree.storage, tree.lab, tree.dataset, tree.audio);
}

/// A project says what it is for and how much it may use (§2.9): 1 TiB unless asked
/// otherwise, more only from an admin or from whoever approves it; 0 is no limit.
#[tokio::test]
async fn group_description_and_quota() {
    const TIB: u64 = 1 << 40;
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let rev = t.account("rev").await;
    let groups = format!("/api/v1/teams/{team}/groups");

    let plain = t.post(&groups, &alice_s, json!({ "name": "plain" })).await.ok();
    assert_eq!(
        (&plain.body["quota"], &plain.body["description"]),
        (&json!(TIB), &json!(""))
    );
    // more than everybody gets is not one's own to take
    t.post(&groups, &alice_s, json!({ "name": "big", "quota": 2 * TIB }))
        .await
        .is(422);
    t.post(&groups, &alice_s, json!({ "name": "big", "quota": 0 }))
        .await
        .is(422);
    let small = t
        .post(
            &groups,
            &alice_s,
            json!({ "name": "small", "quota": 50u64 << 30, "description": "  speech models\n" }),
        )
        .await
        .ok();
    assert_eq!(
        (&small.body["quota"], &small.body["description"]),
        (&json!(50u64 << 30), &json!("speech models"))
    );
    let free = t
        .post(&groups, &t.root, json!({ "name": "free", "quota": 0 }))
        .await
        .ok();
    assert_eq!(free.body["quota"], 0);
    // a person's own group has none
    let all = t.get(&groups, &alice_s).await.ok().body;
    let own = all.as_array().unwrap().iter().find(|g| g["name"] == "alice").unwrap();
    assert_eq!(own["quota"], 100u64 << 30, "a person's own group: 100 GiB");
    // which only an admin changes: nobody gives themselves room without limit
    let mine = format!("/api/v1/groups/{}", own["id"]);
    t.patch(&mine, &alice_s, json!({ "quota": 0 })).await.is(403);
    t.patch(&mine, &alice_s, json!({ "description": "mine" })).await.is(422);
    t.patch(&mine, &t.root, json!({ "name": "alice2" })).await.is(422);
    assert_eq!(
        t.patch(&mine, &t.root, json!({ "quota": 200u64 << 30 }))
            .await
            .ok()
            .body["quota"],
        200u64 << 30
    );
    // a user made later gets it too
    t.member(team, "dora").await;
    let all = t.get(&groups, &t.root).await.ok().body;
    let dora = all.as_array().unwrap().iter().find(|g| g["name"] == "dora").unwrap();
    assert_eq!(dora["quota"], 100u64 << 30);

    // the owner says what it is for; how much is the admin's to say
    let one = format!("/api/v1/groups/{}", small.id());
    let r = t
        .patch(&one, &alice_s, json!({ "description": "new words" }))
        .await
        .ok();
    assert_eq!(
        (&r.body["description"], &r.body["quota"]),
        (&json!("new words"), &json!(50u64 << 30))
    );
    t.patch(&one, &alice_s, json!({ "quota": 0 })).await.is(403);
    t.patch(&one, &bob_s, json!({ "description": "x" })).await.is(403);
    t.patch(&one, &bob_s, json!({})).await.is(403);
    t.patch(&one, &t.root, json!({ "quota": 5 })).await.is(422);
    let r = t.patch(&one, &t.root, json!({ "quota": 3 * TIB })).await.ok();
    assert_eq!(
        (&r.body["description"], &r.body["quota"]),
        (&json!("new words"), &json!(3 * TIB))
    );
    assert_eq!(
        t.patch(&one, &t.root, json!({ "quota": 0 })).await.ok().body["quota"],
        0
    );

    // where projects are reviewed, one may ask for more: whoever decides sees what for and
    // how much, and may give something else
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "group_approval": true }),
    )
    .await
    .ok();
    t.put(
        &format!("/api/v1/teams/{team}/roles/reviewer"),
        &t.root,
        json!({ "accounts": ["rev"] }),
    )
    .await
    .ok();
    let drafts = format!("/api/v1/teams/{team}/drafts");
    let huge = t
        .post(
            &drafts,
            &bob_s,
            json!({ "name": "huge", "quota": 10 * TIB, "description": "video corpus" }),
        )
        .await
        .is(201);
    assert_eq!(
        (&huge.body["status"], &huge.body["quota"]),
        (&json!("draft"), &json!(10 * TIB))
    );
    let d = format!("/api/v1/drafts/{}", huge.id());
    t.post(&format!("{d}/submit"), &bob_s, json!({})).await.ok();
    let seen = t.get(&drafts, &rev).await.ok().body;
    let seen = seen.as_array().unwrap().iter().find(|g| g["name"] == "huge").unwrap();
    assert_eq!(
        (&seen["description"], &seen["quota"]),
        (&json!("video corpus"), &json!(10 * TIB))
    );
    let r = t
        .post(&format!("{d}/approve"), &rev, json!({ "quota": 4 * TIB }))
        .await
        .ok();
    assert_eq!(
        (&r.body["status"], &r.body["quota"]),
        (&json!("active"), &json!(4 * TIB))
    );

    // rejected: whoever asked sees why
    let no = t
        .post(&drafts, &bob_s, json!({ "name": "nope", "quota": 0 }))
        .await
        .is(201)
        .id();
    t.post(&format!("/api/v1/drafts/{no}/submit"), &bob_s, json!({}))
        .await
        .ok();
    t.post(
        &format!("/api/v1/drafts/{no}/reject"),
        &rev,
        json!({ "reason": "say what for" }),
    )
    .await
    .ok();
    let mine = t.get(&format!("/api/v1/drafts/{no}"), &bob_s).await.ok().body;
    assert_eq!(
        (&mine["status"], &mine["reason"]),
        (&json!("rejected"), &json!("say what for"))
    );

    // where projects are not reviewed, a draft is created by its owner, within what
    // everybody gets
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "group_approval": false }),
    )
    .await
    .ok();
    let mid = t
        .post(&drafts, &alice_s, json!({ "name": "mid", "quota": 2 * TIB }))
        .await
        .is(201)
        .id();
    let m = format!("/api/v1/drafts/{mid}");
    t.post(&format!("{m}/submit"), &alice_s, json!({})).await.is(409);
    t.post(&format!("{m}/create"), &alice_s, json!({})).await.is(422);
    t.patch(&m, &alice_s, json!({ "quota": TIB })).await.ok();
    let r = t.post(&format!("{m}/create"), &alice_s, json!({})).await.ok();
    assert_eq!(
        (&r.body["name"], &r.body["quota"], &r.body["status"]),
        (&json!("mid"), &json!(TIB), &json!("active"))
    );
}

/// A machine does several jobs at a time (§10.8): it says which it has in hand, an import
/// goes before a repair, and with its hands full of repairs it still takes imports.
#[tokio::test]
async fn jobs_side_by_side() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let tree = t.tree(team).await;
    let machine = t.machine_token(team, "portal").await;
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice_s,
            json!({ "name": "proj" }),
        )
        .await
        .ok()
        .id();
    let mut vols = Vec::new();
    for name in ["A", "B", "C"] {
        vols.push(
            t.volume(&tree.code, &alice_s, json!({ "name": name, "group": proj }))
                .await,
        );
    }
    let job = |v: i64, body: Value| {
        let (t, at) = (&t, format!("/api/v1/volumes/{v}/jobs"));
        async move { t.post(&at, &t.root, body).await.ok().id() }
    };
    let claim = "/sync/v1/jobs/claim";
    let ra = job(vols[0], json!({ "kind": "repair" })).await;
    let rb = job(vols[1], json!({ "kind": "repair" })).await;
    let ic = job(vols[2], json!({ "kind": "import", "source": "/mnt/old/c" })).await;

    // the import first, though it was asked for last
    assert_eq!(t.post(claim, &machine, json!({})).await.ok().body["id"], ic);
    // what the machine has in hand is not handed out again
    let r = t.post(claim, &machine, json!({ "running": [ic] })).await.ok();
    assert_eq!(r.body["id"], ra);
    // full of repairs: nothing but imports, and there is none
    t.post(claim, &machine, json!({ "running": [ic, ra], "imports_only": true }))
        .await
        .is(204);
    let r = t.post(claim, &machine, json!({ "running": [ic, ra] })).await.ok();
    assert_eq!(r.body["id"], rb);
    t.post(claim, &machine, json!({ "running": [ic, ra, rb] }))
        .await
        .is(204);
    // a job the machine no longer knows of (it restarted) comes back
    let r = t.post(claim, &machine, json!({ "running": [ic, rb] })).await.ok();
    assert_eq!(r.body["id"], ra);
}

/// Machines hear of a change at once (DESIGN §6.2): a request that waits is answered as soon
/// as what it asks for changed, and only then; a change elsewhere in the team does not
/// disturb the other list.
#[tokio::test]
async fn long_polls() {
    use std::time::{Duration, Instant};
    let t = T::new().await;
    let (_, team) = t.team().await;
    let tree = t.tree(team).await;
    let machine = t.machine_token(team, "node01").await;
    let tag = |r: &Reply| r.headers[ETAG].to_str().unwrap().to_string();
    let accounts = tag(&t.get("/sync/v1/snapshot", &machine).await.ok());
    let nodes = tag(&t.get("/sync/v1/nodes", &machine).await.ok());

    // nothing changes: the answer comes when the time is up
    let started = Instant::now();
    t.get_if("/sync/v1/nodes?wait=1", &machine, &nodes).await.is(304);
    assert!(started.elapsed() >= Duration::from_millis(900));

    // a new user changes the accounts, not the volume list
    t.member(team, "bob").await;
    t.get_if("/sync/v1/nodes", &machine, &nodes).await.is(304);
    let accounts2 = tag(&t.get("/sync/v1/snapshot", &machine).await);
    assert_ne!(accounts2, accounts);

    // a volume made while a machine waits wakes it up at once
    let waiting = {
        let (router, machine, nodes) = (t.router.clone(), machine.clone(), nodes.clone());
        tokio::spawn(async move {
            let req = Request::builder()
                .uri("/sync/v1/nodes?wait=20")
                .header(AUTHORIZATION, format!("Bearer {machine}"))
                .header("If-None-Match", nodes)
                .body(Body::empty())
                .unwrap();
            let started = Instant::now();
            let res = router.oneshot(req).await.unwrap();
            (res.status(), started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    t.volume(&tree.code, &t.root, json!({ "name": "Woken", "group": tree.lab }))
        .await;
    let (status, took) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(took < Duration::from_secs(5), "{took:?}");

    // one connection for both: the tags, as soon as either differs
    let nodes2 = tag(&t.get("/sync/v1/nodes", &machine).await);
    let w = t
        .get(
            &format!(
                "/sync/v1/watch?accounts={}&nodes={}&wait=5",
                accounts.trim_matches('"'),
                nodes.trim_matches('"')
            ),
            &machine,
        )
        .await
        .ok();
    assert_eq!(w.body["nodes"], nodes2.trim_matches('"'));
    let (a, n) = (accounts2.trim_matches('"'), nodes2.trim_matches('"'));
    t.get(&format!("/sync/v1/watch?accounts={a}&nodes={n}&wait=1"), &machine)
        .await
        .is(304);

    // a machine waiting for work gets it as soon as it is asked for
    let worker = t.machine_token(team, "portal").await;
    let vol = t
        .volume(&tree.code, &t.root, json!({ "name": "Job", "group": tree.lab }))
        .await;
    let waiting = {
        let (router, worker) = (t.router.clone(), worker.clone());
        tokio::spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/sync/v1/jobs/claim?wait=20")
                .header(AUTHORIZATION, format!("Bearer {worker}"))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let started = Instant::now();
            let res = router.oneshot(req).await.unwrap();
            (res.status(), started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    t.post(
        &format!("/api/v1/volumes/{vol}/jobs"),
        &t.root,
        json!({ "kind": "repair" }),
    )
    .await
    .ok();
    let (status, took) = waiting.await.unwrap();
    assert_eq!(
        (status, took < Duration::from_secs(5)),
        (StatusCode::OK, true),
        "{took:?}"
    );
    // nothing else asked for: 204 when the time is up
    let job = t.get(&format!("/api/v1/volumes/{vol}/jobs"), &t.root).await.ok().body["jobs"][0]["id"].clone();
    t.post("/sync/v1/jobs/claim?wait=1", &worker, json!({ "running": [job] }))
        .await
        .is(204);
}

/// Renaming and removing a volume (§10.4): the machine moves or removes the directory and
/// the record follows; what is below a renamed volume moves along, a name is reserved while
/// a volume is on its way to it, and only an empty volume is removed.
#[tokio::test]
async fn renaming_and_removing() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let tree = t.tree(team).await;
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice_s,
            json!({ "name": "proj" }),
        )
        .await
        .ok()
        .id();
    let made = t
        .post(
            &tree.audio,
            &alice_s,
            json!({ "name": "corpus", "group": proj, "template": "dataset" }),
        )
        .await
        .is(201);
    let vol = made.body[0]["id"].as_i64().unwrap();
    let raw = made.body[1]["id"].as_i64().unwrap();
    let rename = format!("/api/v1/volumes/{vol}/rename");

    // the managers of its group; a partition only a team admin
    t.post(&rename, &bob_s, json!({ "name": "speech" })).await.is(403);
    t.post(
        &format!("/api/v1/volumes/{}/rename", tree.dataset),
        &alice_s,
        json!({ "name": "Data" }),
    )
    .await
    .is(403);
    for bad in ["", ".trash", "a/b", "corpus"] {
        let r = t.post(&rename, &alice_s, json!({ "name": bad })).await;
        assert!(r.status == 422 || r.status == 409, "{bad}: {}", r.status);
    }
    let job = t.post(&rename, &alice_s, json!({ "name": "speech" })).await.is(202);
    assert_eq!(job.body["target"], "Dataset/Audio/speech");
    // the new name is taken from now on, the old one until the machine is done
    let below = tree.audio.clone();
    t.post(&below, &alice_s, json!({ "name": "speech", "group": proj }))
        .await
        .is(409);
    t.post(&below, &alice_s, json!({ "name": "corpus", "group": proj }))
        .await
        .is(409);
    t.work(team).await;
    let v = t.get(&format!("/api/v1/volumes/{raw}"), &alice_s).await.ok();
    assert_eq!(v.body["path"], "Dataset/Audio/speech/raw");
    let v = t.get(&format!("/api/v1/volumes/{vol}"), &alice_s).await.ok();
    assert_eq!(
        (v.body["name"].clone(), v.body["path"].clone()),
        (json!("speech"), json!("Dataset/Audio/speech"))
    );
    let machine = t.machine_token(team, "node").await;
    let nodes = t.snapshot_nodes(&machine).await;
    assert!(nodes.contains("Dataset/Audio/speech/raw") && !nodes.contains("corpus"));

    // removing: only with nothing below it, by its managers
    t.post(&format!("/api/v1/volumes/{vol}/remove"), &alice_s, json!({}))
        .await
        .is(409);
    t.post(&format!("/api/v1/volumes/{raw}/remove"), &bob_s, json!({}))
        .await
        .is(403);
    t.post(&format!("/api/v1/volumes/{raw}/remove"), &alice_s, json!({}))
        .await
        .is(202);
    t.work(team).await;
    t.get(&format!("/api/v1/volumes/{raw}"), &alice_s).await.is(404);
    // a volume made below it while the removal waits: the machine is not asked to remove
    let pre = made.body[2]["id"].as_i64().unwrap();
    t.post(&format!("/api/v1/volumes/{pre}/remove"), &alice_s, json!({}))
        .await
        .is(202);
    t.post(
        &format!("/api/v1/volumes/{pre}/children"),
        &alice_s,
        json!({ "name": "late", "group": proj }),
    )
    .await
    .is(201);
    let worker = t.machine_token(team, "w").await;
    t.post("/sync/v1/jobs/claim", &worker, json!({})).await.is(204);
    let jobs = t.get(&format!("/api/v1/volumes/{pre}/jobs"), &alice_s).await.ok();
    assert_eq!(jobs.body["jobs"][0]["status"], "cancelled");
}

/// Moving a volume (§10.4): a rename into another level of the same storage, taking what
/// creating there takes; what is below it moves along and the record follows the machine.
/// DESIGN §2.12 (v0.42): a private project with two subgroups. Whoever is in a subgroup is in
/// the project too, on the machines and in the portal; below the project's private volume each
/// subgroup keeps a volume the other one does not reach.
#[tokio::test]
async fn subgroups() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let (_, carol_s) = t.member(team, "carol").await;
    let (_, dan_s) = t.member(team, "dan").await;
    let (_, erin_s) = t.member(team, "erin").await;
    let tree = t.tree(team).await;
    let groups = format!("/api/v1/teams/{team}/groups");
    let group = |id: i64| format!("/api/v1/groups/{id}");
    let anti = t
        .post(
            &groups,
            &alice_s,
            json!({ "name": "antispoof", "visibility": "private" }),
        )
        .await
        .ok()
        .id();
    t.put(
        &format!("{}/members", group(anti)),
        &t.root,
        json!({ "users": ["alice", "bob", "erin"] }),
    )
    .await
    .ok();
    t.put(
        &format!("{}/admins", group(anti)),
        &alice_s,
        json!({ "users": ["erin"] }),
    )
    .await
    .ok();
    let other = t.post(&groups, &alice_s, json!({ "name": "other" })).await.ok().id();
    let top = t
        .volume(&tree.code, &alice_s, json!({ "name": "Antispoof", "group": anti }))
        .await;
    let below = format!("/api/v1/volumes/{top}/children");
    // a private volume: below it only its group, so far
    t.post(&below, &alice_s, json!({ "name": "Other", "group": other }))
        .await
        .is(422);

    // whoever manages the project makes subgroups, not reviewed where projects are
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "group_approval": true }),
    )
    .await
    .ok();
    t.post(&groups, &bob_s, json!({ "name": "anti-data", "parent": anti }))
        .await
        .is(403);
    let made = t
        .post(&groups, &alice_s, json!({ "name": "anti-data", "parent": anti }))
        .await
        .ok();
    assert_eq!(
        (
            made.body["status"].clone(),
            made.body["parent_id"].clone(),
            made.body["visibility"].clone()
        ),
        (json!("active"), json!(anti), json!("private"))
    );
    let data = made.id();
    let code = t
        .post(&groups, &erin_s, json!({ "name": "anti-code", "parent": anti }))
        .await
        .ok()
        .id();
    // only below a project group
    let everyone = t.everyone(team).await;
    t.post(&groups, &t.root, json!({ "name": "x", "parent": everyone }))
        .await
        .is(422);
    let all = t.get(&groups, &alice_s).await.ok();
    let alices = all
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["name"] == "alice")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    t.post(&groups, &alice_s, json!({ "name": "x", "parent": alices }))
        .await
        .is(422);
    t.put(
        &format!("{}/members", group(data)),
        &t.root,
        json!({ "users": ["alice", "carol"] }),
    )
    .await
    .ok();
    t.put(
        &format!("{}/members", group(code)),
        &t.root,
        json!({ "users": ["erin", "dan"] }),
    )
    .await
    .ok();

    // the machines: the project has everybody of both subgroups
    let machine = t.machine_token(team, "node").await;
    let snap = t.snapshot(&machine).await;
    let on_nodes = |name: &str| {
        let mut m = snap.groups.iter().find(|g| g.name == name).unwrap().members.clone();
        m.sort();
        m
    };
    assert_eq!(on_nodes("antispoof"), ["alice", "bob", "carol", "dan", "erin"]);
    assert_eq!(on_nodes("anti-data"), ["alice", "carol"]);
    assert_eq!(on_nodes("anti-code"), ["dan", "erin"]);
    // the page: its own members, everybody in it, its subgroups
    let d = t.get(&group(anti), &alice_s).await.ok().body;
    assert_eq!(d["members"], json!(["alice", "bob", "erin"]));
    assert_eq!(d["all_members"], json!(["alice", "bob", "carol", "dan", "erin"]));
    assert_eq!(names(&d["subgroups"], "name"), ["anti-code", "anti-data"]);
    // carol is in the project through anti-data: she sees it and anti-data, not anti-code
    let seen = t.get(&group(anti), &carol_s).await.ok().body;
    assert_eq!(names(&seen["subgroups"], "name"), ["anti-data"]);
    assert_eq!(
        t.get(&group(data), &carol_s).await.ok().body["parent"]["name"],
        "antispoof"
    );
    t.get(&group(code), &carol_s).await.is(404);
    t.get(&group(data), &bob_s).await.is(404);
    let me = t.get("/api/v1/me", &carol_s).await.ok().body;
    assert!(me["member_of"].as_array().unwrap().contains(&json!(anti)));

    // each subgroup gets a volume below the private one; another group still does not
    let dvol = t
        .volume(&below, &alice_s, json!({ "name": "Dataset", "group": data }))
        .await;
    let cvol = t
        .volume(&below, &erin_s, json!({ "name": "Code", "group": code }))
        .await;
    t.post(&below, &alice_s, json!({ "name": "Other", "group": other }))
        .await
        .is(422);
    t.get(&format!("/api/v1/volumes/{dvol}"), &carol_s).await.ok();
    let listed = t
        .get(
            &format!("/api/v1/storages/{}/volumes?parent={top}", tree.storage),
            &carol_s,
        )
        .await
        .ok();
    // the other subgroup's volume shows its name only, as `ls` on the NAS does (§10.9)
    let enters = |v: &Value| {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["name"].as_str().unwrap().to_string(), i["enters"].as_bool().unwrap()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        enters(&listed.body),
        [("Code".to_string(), false), ("Dataset".to_string(), true)]
    );
    t.get(&format!("/api/v1/volumes/{cvol}"), &carol_s).await.is(403);
    t.get(
        &format!("/api/v1/storages/{}/volumes?parent={cvol}", tree.storage),
        &carol_s,
    )
    .await
    .is(403);
    let listed = t
        .get(
            &format!("/api/v1/storages/{}/volumes?parent={top}", tree.storage),
            &dan_s,
        )
        .await
        .ok();
    assert_eq!(
        enters(&listed.body),
        [("Code".to_string(), true), ("Dataset".to_string(), false)]
    );
    // bob, in the project only, enters neither
    let listed = t
        .get(
            &format!("/api/v1/storages/{}/volumes?parent={top}", tree.storage),
            &bob_s,
        )
        .await
        .ok();
    assert_eq!(
        enters(&listed.body),
        [("Code".to_string(), false), ("Dataset".to_string(), false)]
    );
    // where the project lets its members create, a subgroup member does: for herself, and
    // for the subgroup once she manages it
    t.patch(
        &format!("/api/v1/volumes/{top}"),
        &alice_s,
        json!({ "child_policy": "members" }),
    )
    .await
    .ok();
    let mine = t.get(&groups, &carol_s).await.ok();
    let carols = mine
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["name"] == "carol")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    t.post(&below, &carol_s, json!({ "name": "carol", "group": carols }))
        .await
        .is(201);
    t.post(&below, &carol_s, json!({ "name": "More", "group": data }))
        .await
        .is(403);
    t.put(
        &format!("{}/admins", group(data)),
        &erin_s,
        json!({ "users": ["carol"] }),
    )
    .await
    .ok();
    t.post(&below, &carol_s, json!({ "name": "More", "group": data }))
        .await
        .is(201);
    t.post(&below, &dan_s, json!({ "name": "More2", "group": data }))
        .await
        .is(403);

    // the project's managers hand a subgroup to somebody; its own admin does not
    t.put(&format!("{}/owner", group(data)), &carol_s, json!({ "user": "carol" }))
        .await
        .is(403);
    let r = t
        .put(&format!("{}/owner", group(data)), &erin_s, json!({ "user": "carol" }))
        .await
        .ok();
    assert_eq!(r.body["owner"], "carol");
    t.put(&format!("{}/owner", group(data)), &erin_s, json!({ "user": null }))
        .await
        .is(422);

    // going below a group takes both sides: the group's owner and a manager of the group
    // above; an admin of the group is not enough, as the managers above get to own it
    let parent = |id: i64| format!("{}/parent", group(id));
    let dans = t
        .post(&groups, &t.root, json!({ "name": "dans", "owner": "dan" }))
        .await
        .ok()
        .id();
    t.put(&format!("{}/admins", group(dans)), &dan_s, json!({ "users": ["erin"] }))
        .await
        .ok();
    t.put(&parent(dans), &dan_s, json!({ "parent": anti })).await.is(403);
    t.put(&parent(dans), &erin_s, json!({ "parent": anti })).await.is(403);
    let r = t.put(&parent(other), &alice_s, json!({ "parent": anti })).await.ok();
    assert_eq!(r.body["parent"]["name"], "antispoof");
    // leaving takes either side: the managers above count as its owners
    let r = t.put(&parent(other), &erin_s, json!({ "parent": null })).await.ok();
    assert_eq!(r.body["parent_id"], Value::Null);
    // never below itself; not while a volume would be cut off
    t.put(&parent(anti), &t.root, json!({ "parent": data })).await.is(422);
    let r = t.put(&parent(data), &t.root, json!({ "parent": null })).await.is(409);
    assert!(r.body["error"]
        .as_str()
        .unwrap()
        .contains("Code/Antispoof/Dataset would become unreachable"));
    let r = t.put(&parent(other), &t.root, json!({ "parent": anti })).await.ok();
    assert_eq!(r.body["parent"]["name"], "antispoof");
    t.post(&below, &alice_s, json!({ "name": "Other", "group": other }))
        .await
        .is(201);
    // a project with subgroups is not deleted
    let r = t.delete(&group(anti), &t.root).await.is(409);
    assert!(r.body["error"].as_str().unwrap().contains("subgroups"));

    // joining a subgroup is joining the groups above too (max_groups_per_user, §10.5)
    let (_, _frank_s) = t.member(team, "frank").await;
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "max_groups_per_user": 2 }),
    )
    .await
    .ok();
    let r = t
        .put(
            &format!("{}/members", group(code)),
            &t.root,
            json!({ "users": ["erin", "dan", "frank"] }),
        )
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().contains("frank"));
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "max_groups_per_user": 3 }),
    )
    .await
    .ok();
    t.put(
        &format!("{}/members", group(code)),
        &t.root,
        json!({ "users": ["erin", "dan", "frank"] }),
    )
    .await
    .ok();
}

#[tokio::test]
async fn moving_a_volume() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let tree = t.tree(team).await;
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice_s,
            json!({ "name": "proj" }),
        )
        .await
        .ok()
        .id();
    let made = t
        .post(
            &tree.audio,
            &alice_s,
            json!({ "name": "corpus", "group": proj, "template": "dataset" }),
        )
        .await
        .is(201);
    let vol = made.body[0]["id"].as_i64().unwrap();
    let raw = made.body[1]["id"].as_i64().unwrap();
    let id_of = |at: &str| at.split('/').nth(4).unwrap().parse::<i64>().unwrap();
    let (audio, code) = (id_of(&tree.audio), id_of(&tree.code));
    let rename = format!("/api/v1/volumes/{vol}/rename");

    // only its managers; at the new place, what creating there takes
    t.post(&rename, &bob_s, json!({ "parent": code })).await.is(403);
    t.post(&rename, &alice_s, json!({ "parent": tree.dataset }))
        .await
        .is(403);
    t.post(&rename, &alice_s, json!({ "parent": null })).await.is(403);
    t.post(&rename, &alice_s, json!({})).await.is(422);
    t.post(&rename, &alice_s, json!({ "parent": audio })).await.is(409);
    t.post(&rename, &alice_s, json!({ "parent": raw })).await.is(422);
    t.post(&rename, &alice_s, json!({ "parent": vol })).await.is(422);
    // another storage is another dataset: nothing is copied
    let other = t
        .post(
            &format!("/api/v1/teams/{team}/storages"),
            &t.root,
            json!({ "name": "nas08", "nfs_host": "10.0.0.8", "nfs_path": "/mnt/pool" }),
        )
        .await
        .is(201)
        .id();
    let elsewhere = t
        .volume(
            &format!("/api/v1/storages/{other}/volumes"),
            &t.root,
            json!({ "name": "Else", "group": tree.lab }),
        )
        .await;
    t.post(&rename, &t.root, json!({ "parent": elsewhere })).await.is(422);
    // below a volume that lets nobody else in, a project's volume could not be reached
    let closed = t
        .volume(
            &tree.code,
            &t.root,
            json!({ "name": "Closed", "group": tree.lab, "other_mode": "none" }),
        )
        .await;
    t.post(&rename, &t.root, json!({ "parent": closed })).await.is(422);

    let job = t.post(&rename, &alice_s, json!({ "parent": code })).await.is(202);
    assert_eq!(job.body["target"], "Code/corpus");
    // the new place is taken from now on
    t.post(&tree.code, &alice_s, json!({ "name": "corpus", "group": proj }))
        .await
        .is(409);
    t.work(team).await;
    let v = t.get(&format!("/api/v1/volumes/{vol}"), &alice_s).await.ok();
    assert_eq!(
        (v.body["parent_id"].clone(), v.body["path"].clone()),
        (json!(code), json!("Code/corpus"))
    );
    let v = t.get(&format!("/api/v1/volumes/{raw}"), &alice_s).await.ok();
    assert_eq!(v.body["path"], "Code/corpus/raw");
    let level = |p: i64| format!("/api/v1/storages/{}/volumes?parent={p}", tree.storage);
    let names = |r: &Value| -> Vec<String> {
        r["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(!names(&t.get(&level(audio), &alice_s).await.ok().body).contains(&"corpus".into()));
    assert!(names(&t.get(&level(code), &alice_s).await.ok().body).contains(&"corpus".into()));
    let machine = t.machine_token(team, "node").await;
    let nodes = t.snapshot_nodes(&machine).await;
    assert!(nodes.contains("Code/corpus/raw") && !nodes.contains("Dataset/Audio/corpus"));

    // back, under another name; a team admin moves it to the top
    t.post(&rename, &alice_s, json!({ "parent": audio, "name": "speech" }))
        .await
        .is(202);
    t.work(team).await;
    let v = t.get(&format!("/api/v1/volumes/{vol}"), &alice_s).await.ok();
    assert_eq!(v.body["path"], "Dataset/Audio/speech");
    t.post(&rename, &t.root, json!({ "parent": null })).await.is(202);
    t.work(team).await;
    let v = t.get(&format!("/api/v1/volumes/{vol}"), &alice_s).await.ok();
    assert_eq!(
        (v.body["parent_id"].clone(), v.body["path"].clone()),
        (Value::Null, json!("speech"))
    );
    // now a partition: moving it on takes a team admin
    t.post(&rename, &alice_s, json!({ "parent": code })).await.is(403);
    t.post(&rename, &t.root, json!({ "parent": code })).await.is(202);
    t.work(team).await;

    // the place it was to go was renamed before the machine came to it: not moved
    let target = t
        .volume(&tree.code, &alice_s, json!({ "name": "target", "group": proj }))
        .await;
    t.post(
        &format!("/api/v1/volumes/{target}/rename"),
        &alice_s,
        json!({ "name": "target2" }),
    )
    .await
    .is(202);
    t.post(&rename, &alice_s, json!({ "parent": target })).await.is(202);
    t.work(team).await;
    let jobs = t.get(&format!("/api/v1/volumes/{vol}/jobs"), &alice_s).await.ok();
    assert_eq!(
        (
            jobs.body["jobs"][0]["status"].clone(),
            jobs.body["jobs"][0]["message"].clone()
        ),
        (
            json!("cancelled"),
            json!("the place it was to go is not there any more")
        )
    );
    let v = t.get(&format!("/api/v1/volumes/{vol}"), &alice_s).await.ok();
    assert_eq!(v.body["path"], "Code/speech");
}

/// A volume's jobs, newest first: kind, status, and whether a repair follows.
async fn jobs_of(t: &T, volume: i64, token: &str) -> Vec<(String, String, bool)> {
    let r = t.get(&format!("/api/v1/volumes/{volume}/jobs"), token).await.ok();
    r.body["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| {
            (
                j["kind"].as_str().unwrap().to_string(),
                j["status"].as_str().unwrap().to_string(),
                j["then_repair"].as_bool().unwrap(),
            )
        })
        .collect()
}

/// Joining a project group takes the person's yes (§2.4): its managers invite, the person
/// accepts or declines; a team admin may put people in anyway; leaving needs nobody's yes.
#[tokio::test]
async fn joining_takes_a_yes() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let (_, carol_s) = t.member(team, "carol").await;
    let groups = format!("/api/v1/teams/{team}/groups");
    let id = t
        .post(&groups, &alice_s, json!({ "name": "hush", "visibility": "private" }))
        .await
        .ok()
        .id();
    let g = format!("/api/v1/groups/{id}");
    let invite = format!("{g}/invitations");
    let answer = |what: &str| format!("/api/v1/me/invitations/{id}/{what}");
    let kinds = |v: &Value| -> Vec<String> { names(&v["items"], "kind") };

    // asked: told, on the to-do list, and the private group is there for them to look at
    t.get(&g, &bob_s).await.is(404);
    t.post(&invite, &alice_s, json!({ "users": ["bob"] })).await.ok();
    t.post(&invite, &alice_s, json!({ "users": ["alice"] })).await.is(409);
    let told = t.get("/api/v1/me/notifications", &bob_s).await.ok().body;
    assert_eq!(kinds(&told), ["group.invited"]);
    assert_eq!(
        (told["items"][0]["data"]["by"].clone(), told["items"][0]["link"].clone()),
        (json!("alice"), json!("/todo"))
    );
    let todo = t.get("/api/v1/me/todo", &bob_s).await.ok().body;
    assert_eq!(kinds(&todo), ["invitation"]);
    assert_eq!(
        (todo["items"][0]["id"].as_i64(), todo["items"][0]["by"].clone()),
        (Some(id), json!("alice"))
    );
    assert_eq!(t.get("/api/v1/me/badges", &bob_s).await.ok().body["todo"], 1);
    let mine = t.get("/api/v1/me/invitations", &bob_s).await.ok().body;
    assert_eq!(mine["invitations"][0]["group"]["name"], "hush");
    assert_eq!(t.get(&g, &bob_s).await.ok().body["invited"], json!(["bob"]));
    // asking again changes nothing and tells nobody twice
    t.post(&invite, &alice_s, json!({ "users": ["bob"] })).await.ok();
    assert_eq!(
        kinds(&t.get("/api/v1/me/notifications", &bob_s).await.ok().body).len(),
        1
    );
    // nobody answers for somebody else
    t.post(&answer("accept"), &carol_s, json!({})).await.is(404);

    // declined: gone, the group hidden again, whoever asked is told
    t.post(&answer("decline"), &bob_s, json!({})).await.is(204);
    t.get(&g, &bob_s).await.is(404);
    assert_eq!(
        kinds(&t.get("/api/v1/me/notifications", &alice_s).await.ok().body),
        ["invitation.declined"]
    );

    // taken back before an answer
    t.post(&invite, &alice_s, json!({ "users": ["bob", "carol"] }))
        .await
        .ok();
    t.delete(&format!("{invite}/carol"), &bob_s).await.is(403);
    let r = t.delete(&format!("{invite}/carol"), &alice_s).await.ok();
    assert_eq!(r.body["invited"], json!(["bob"]));
    t.delete(&format!("{invite}/carol"), &alice_s).await.is(404);
    t.post("/api/v1/me/invitations/0/accept", &carol_s, json!({}))
        .await
        .is(404);

    // accepted: a member, whoever asked is told; a team's group limit still holds
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "max_groups_per_user": 1 }),
    )
    .await
    .ok();
    t.post(&answer("accept"), &bob_s, json!({})).await.is(409);
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "max_groups_per_user": null }),
    )
    .await
    .ok();
    t.post(&answer("accept"), &bob_s, json!({})).await.ok();
    let r = t.get(&g, &bob_s).await.ok();
    assert_eq!(
        (r.body["members"].clone(), r.body["invited"].clone()),
        (json!(["alice", "bob"]), json!([]))
    );
    assert_eq!(
        kinds(&t.get("/api/v1/me/notifications", &alice_s).await.ok().body),
        ["invitation.accepted", "invitation.declined"]
    );
    assert_eq!(t.get("/api/v1/me/todo", &bob_s).await.ok().body["items"], json!([]));

    // a team admin puts people in anyway, and their pending invitation goes with it
    t.post(&invite, &alice_s, json!({ "users": ["carol"] })).await.ok();
    let r = t
        .put(
            &format!("{g}/members"),
            &t.root,
            json!({ "users": ["alice", "bob", "carol"] }),
        )
        .await
        .ok();
    assert_eq!(
        (r.body["members"].clone(), r.body["invited"].clone()),
        (json!(["alice", "bob", "carol"]), json!([]))
    );
    assert_eq!(
        kinds(&t.get("/api/v1/me/notifications", &carol_s).await.ok().body)[0],
        "member.added"
    );
    // leaving takes nobody's yes
    t.put(
        &format!("{g}/members"),
        &alice_s,
        json!({ "users": ["alice", "carol"] }),
    )
    .await
    .ok();
    assert_eq!(
        kinds(&t.get("/api/v1/me/notifications", &bob_s).await.ok().body)[0],
        "member.removed"
    );

    // a draft's members are asked once the project is made; only the owner is in at first
    let d = t
        .post(
            &format!("/api/v1/teams/{team}/drafts"),
            &alice_s,
            json!({ "name": "later" }),
        )
        .await
        .is(201)
        .id();
    t.put(
        &format!("/api/v1/drafts/{d}/members"),
        &alice_s,
        json!({ "users": ["bob"] }),
    )
    .await
    .ok();
    let made = t
        .post(&format!("/api/v1/drafts/{d}/create"), &alice_s, json!({}))
        .await
        .ok();
    let made = made.body["id"].as_i64().unwrap();
    let r = t.get(&format!("/api/v1/groups/{made}"), &alice_s).await.ok();
    assert_eq!(
        (r.body["members"].clone(), r.body["invited"].clone()),
        (json!(["alice"]), json!(["bob"]))
    );
    let todo = t.get("/api/v1/me/todo", &bob_s).await.ok().body;
    assert_eq!(todo["items"][0]["id"].as_i64(), Some(made));
}

/// Handing a volume to another group: what is in it still carries the old group, so a
/// repair follows (§10.2), queued at once or after the job the volume has open. Restoring it
/// into another group is a handing over too.
#[tokio::test]
async fn handing_a_volume_over_repairs_it() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let tree = t.tree(team).await;
    let groups = format!("/api/v1/teams/{team}/groups");
    let proj = t.post(&groups, &alice_s, json!({ "name": "proj" })).await.ok().id();
    let next = t.post(&groups, &alice_s, json!({ "name": "next" })).await.ok().id();
    let vol = t
        .volume(
            &tree.audio,
            &alice_s,
            json!({ "name": "corpus", "group": proj, "template": null }),
        )
        .await;
    let at = format!("/api/v1/volumes/{vol}");
    let row = |kind: &str, status: &str, then: bool| (kind.to_string(), status.to_string(), then);

    // the same group: nothing to repair
    t.patch(&at, &alice_s, json!({ "group": proj, "group_mode": "ro" }))
        .await
        .ok();
    assert!(jobs_of(&t, vol, &alice_s).await.is_empty());

    // another group: a repair, asked for by whoever handed it over; one queued is enough
    t.patch(&at, &alice_s, json!({ "group": next })).await.ok();
    assert_eq!(jobs_of(&t, vol, &alice_s).await, [row("repair", "queued", false)]);
    t.patch(&at, &alice_s, json!({ "group": proj })).await.ok();
    assert_eq!(jobs_of(&t, vol, &alice_s).await, [row("repair", "queued", false)]);

    // one already running works with the old group: another follows it
    let worker = t.machine_token(team, "w").await;
    let order = t.post("/sync/v1/jobs/claim", &worker, json!({})).await.ok();
    t.patch(&at, &alice_s, json!({ "group": next })).await.ok();
    assert_eq!(jobs_of(&t, vol, &alice_s).await, [row("repair", "running", true)]);
    t.post(
        &format!("/sync/v1/jobs/{}/finish", order.body["id"]),
        &worker,
        json!({ "ok": true, "scanned": 1, "changed": 1 }),
    )
    .await
    .is(204);
    assert_eq!(
        jobs_of(&t, vol, &alice_s).await,
        [row("repair", "queued", false), row("repair", "done", true)]
    );
    t.work(team).await;

    // a directory on its way to the trash is not repaired
    t.delete(&at, &alice_s).await.is(202);
    t.patch(&at, &alice_s, json!({ "group": proj })).await.ok();
    t.work(team).await;
    let jobs = jobs_of(&t, vol, &alice_s).await;
    assert_eq!(
        jobs[..2],
        [row("measure", "done", false), row("archive", "done", false)]
    );

    // back from the trash into another group: repaired right after
    t.post(&format!("{at}/restore"), &t.root, json!({ "group": next }))
        .await
        .is(202);
    assert_eq!(jobs_of(&t, vol, &alice_s).await[0], row("restore", "queued", true));
    t.work(team).await;
    let jobs = jobs_of(&t, vol, &alice_s).await;
    assert_eq!(jobs[..2], [row("repair", "done", false), row("restore", "done", true)]);
    // into its own group: nothing more
    t.delete(&at, &alice_s).await.is(202);
    t.work(team).await;
    t.post(&format!("{at}/restore"), &alice_s, json!({})).await.is(202);
    t.work(team).await;
    assert_eq!(jobs_of(&t, vol, &alice_s).await[0], row("restore", "done", false));
}

/// What waits for a decision, and what people are told (§2.10): the to-do list is the
/// requests themselves, gone for every reviewer once one decided; notifications go to whoever
/// asked or is concerned, never to whoever did it.
#[tokio::test]
async fn todo_and_notifications() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, bob_s) = t.member(team, "bob").await;
    let tree = t.tree(team).await;
    let rev = t.account("rev").await;
    t.put(
        &format!("/api/v1/teams/{team}/roles/reviewer"),
        &t.root,
        json!({ "accounts": ["rev"] }),
    )
    .await
    .ok();
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "group_approval": true, "registration_mode": "approval" }),
    )
    .await
    .ok();
    let kinds = |v: &Value| -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["kind"].as_str().unwrap().to_string())
            .collect()
    };

    // two requests wait: a project and a registration
    let asked = t
        .post(
            &format!("/api/v1/teams/{team}/drafts"),
            &alice_s,
            json!({ "name": "speech", "description": "speech models" }),
        )
        .await
        .is(201)
        .id();
    // a draft is nobody else's business until it is submitted
    assert_eq!(t.get("/api/v1/me/todo", &rev).await.ok().body["items"], json!([]));
    t.post(&format!("/api/v1/drafts/{asked}/submit"), &alice_s, json!({}))
        .await
        .ok();
    let applied = t
        .post(&format!("/api/v1/register/{team}"), "", application("carol"))
        .await
        .is(201);
    let request = applied.body["request"]["id"].as_i64().unwrap();
    let carol = t.login("carol", "carol-password").await;
    let todo = t.get("/api/v1/me/todo", &rev).await.ok().body;
    assert_eq!(kinds(&todo), ["registration", "group"]);
    assert_eq!(todo["items"][1]["by"], "alice");
    assert_eq!(todo["items"][1]["detail"]["description"], "speech models");
    assert_eq!(t.get("/api/v1/me/badges", &rev).await.ok().body["todo"], 2);
    // nothing for those who may not decide
    assert_eq!(t.get("/api/v1/me/todo", &bob_s).await.ok().body["items"], json!([]));
    // those who may decide are told, not whoever asked
    let told = t.get("/api/v1/me/notifications", &rev).await.ok().body;
    assert_eq!(kinds(&told), ["registration.asked", "group.asked"]);
    assert_eq!(
        (told["items"][1]["data"]["by"].clone(), told["items"][1]["link"].clone()),
        (json!("alice"), json!(format!("/drafts/{asked}")))
    );
    assert_eq!(told["items"][0]["data"]["username"], "carol");
    assert!(kinds(&t.get("/api/v1/me/notifications", &bob_s).await.ok().body).is_empty());

    // one reviewer decides: gone for everybody; whoever asked is told
    t.post(
        &format!("/api/v1/drafts/{asked}/reject"),
        &rev,
        json!({ "reason": "say more" }),
    )
    .await
    .ok();
    t.post(
        &format!("/api/v1/teams/{team}/registrations/{request}"),
        &t.root,
        json!({ "action": "approve", "username": "carol", "uid": 5100 }),
    )
    .await
    .ok();
    assert_eq!(t.get("/api/v1/me/todo", &rev).await.ok().body["items"], json!([]));
    assert_eq!(t.get("/api/v1/me/todo", &t.root).await.ok().body["items"], json!([]));
    let mine = t.get("/api/v1/me/notifications", &alice_s).await.ok().body;
    assert_eq!(
        (kinds(&mine), mine["unread"].clone()),
        (vec!["group.rejected".to_string()], json!(1))
    );
    assert_eq!(
        (
            mine["items"][0]["data"]["reason"].clone(),
            mine["items"][0]["link"].clone()
        ),
        (json!("say more"), json!(format!("/drafts/{asked}")))
    );
    let theirs = t.get("/api/v1/me/notifications", &carol).await.ok().body;
    assert_eq!(kinds(&theirs), ["registration.approved"]);
    // the reviewer is not told what they did
    assert_eq!(
        kinds(&t.get("/api/v1/me/notifications", &rev).await.ok().body),
        ["registration.asked", "group.asked"]
    );

    // members: those added or taken out hear of it, not who did it
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &t.root,
            json!({ "name": "proj" }),
        )
        .await
        .ok()
        .id();
    let members = format!("/api/v1/groups/{proj}/members");
    t.put(&members, &t.root, json!({ "users": ["alice", "bob"] }))
        .await
        .ok();
    t.put(&members, &t.root, json!({ "users": ["bob"] })).await.ok();
    let mine = t.get("/api/v1/me/notifications", &alice_s).await.ok().body;
    assert_eq!(kinds(&mine), ["member.removed", "member.added", "group.rejected"]);
    assert_eq!(mine["items"][1]["data"]["by"], "root");
    assert_eq!(
        kinds(&t.get("/api/v1/me/notifications", &bob_s).await.ok().body),
        ["member.added"]
    );

    // NAS work: whoever asked hears how it ended, once the machine is done
    let vol = t
        .volume(&tree.code, &t.root, json!({ "name": "Work", "group": proj }))
        .await;
    t.post(
        &format!("/api/v1/volumes/{vol}/rename"),
        &t.root,
        json!({ "name": "Done" }),
    )
    .await
    .is(202);

    let before = t.get("/api/v1/me/notifications", &t.root).await.ok().body;
    assert!(!kinds(&before).contains(&"job.done".to_string()));
    t.work(team).await;
    let theirs = t.get("/api/v1/me/notifications", &t.root).await.ok().body;
    let done = theirs["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "job.done")
        .unwrap();
    assert_eq!(
        (
            done["data"]["job"].clone(),
            done["data"]["target"].clone(),
            done["link"].clone()
        ),
        (json!("rename"), json!("Code/Done"), json!(format!("/volumes/{vol}")))
    );

    // read: one, then all
    let first = mine["items"][0]["id"].clone();
    let r = t
        .post("/api/v1/me/notifications/read", &alice_s, json!({ "ids": [first] }))
        .await
        .ok();
    assert_eq!(r.body["unread"], 2);
    let r = t.post("/api/v1/me/notifications/read", &alice_s, json!({})).await.ok();
    assert_eq!(r.body["unread"], 0);
    assert_eq!(
        t.get("/api/v1/me/badges", &alice_s).await.ok().body,
        json!({ "unread": 0, "todo": 0 })
    );
    // nobody reads another's
    t.post("/api/v1/me/notifications/read", &bob_s, json!({ "ids": [first] }))
        .await
        .ok();
    assert_eq!(t.get("/api/v1/me/badges", &bob_s).await.ok().body["unread"], 1);
    let _ = (tree.storage, tree.lab, tree.dataset, tree.audio);
}

/// Homes made when a user is made (§6.4): where they go is the team's; the machine gets the
/// ones to make and says how it went; an admin may ask again.
#[tokio::test]
async fn homes_for_new_users() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (alice, alice_s) = t.member(team, "alice").await;
    let machine = t.machine_token(team, "portal").await;
    let order = || async { t.get("/sync/v1/homes", &machine).await.ok().body };
    // no place for homes: nothing to make, and nobody waits for one
    assert_eq!(order().await["homes"], json!([]));
    let settings = format!("/api/v1/teams/{team}");
    for bad in [
        json!({ "home_nfs": "nas07" }),
        json!({ "home_nfs": "10.0.0.7:pool" }),
        json!({ "home_mode": "0640" }),
        json!({ "home_skel": "skel" }),
    ] {
        t.patch(&settings, &t.root, bad).await.is(422);
    }
    t.patch(&settings, &alice_s, json!({ "home_nfs": "10.0.0.7:/pool/Home" }))
        .await
        .is(403);
    let r = t
        .patch(
            &settings,
            &t.root,
            json!({ "home_nfs": "10.0.0.7:/pool/Home", "home_mode": "0770" }),
        )
        .await
        .ok();
    assert_eq!(
        (
            r.body["home_nfs"].clone(),
            r.body["home_skel"].clone(),
            r.body["home_mode"].clone()
        ),
        (json!("10.0.0.7:/pool/Home"), json!("/etc/skel"), json!("0770"))
    );
    // users from before are left alone
    assert_eq!(order().await["homes"], json!([]));

    // a new user's home is to be made; one with a home of their own by its name; one outside not
    let (bob, _) = t.member(team, "bob").await;
    let users = format!("/api/v1/teams/{team}/users");
    let carol = t
        .post(&users, &t.root, json!({ "username": "carol", "home": "/home/Carol" }))
        .await
        .ok()
        .id();
    t.post(&users, &t.root, json!({ "username": "dave", "home": "/data/dave" }))
        .await
        .ok();
    let o = order().await;
    assert_eq!(
        (o["nfs_host"].clone(), o["nfs_path"].clone(), o["mode"].clone()),
        (json!("10.0.0.7"), json!("/pool/Home"), json!("0770"))
    );
    let dirs: Vec<_> = o["homes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["dir"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(dirs, ["bob", "Carol"]);
    assert_eq!(o["homes"][0]["uid"], o["homes"][0]["gid"]);
    let shown = t.get(&format!("{users}/{bob}"), &t.root).await.ok().body;
    assert_eq!(shown["home_state"], "pending");

    // the machine says how it went
    t.post(&format!("/sync/v1/homes/{bob}"), &machine, json!({ "ok": true }))
        .await
        .is(204);
    t.post(
        &format!("/sync/v1/homes/{carol}"),
        &machine,
        json!({ "ok": false, "message": "permission denied" }),
    )
    .await
    .is(204);
    assert_eq!(order().await["homes"], json!([]));
    let shown = t.get(&format!("{users}/{carol}"), &t.root).await.ok().body;
    assert_eq!(
        (shown["home_state"].clone(), shown["home_message"].clone()),
        (json!("failed"), json!("permission denied"))
    );
    let org = t.get(&settings, &t.root).await.ok().body["org_id"].clone();
    let other = t
        .post(
            &format!("/api/v1/orgs/{org}/teams"),
            &t.root,
            json!({ "name": "other", "uid_ranges": [[7000, 7999]], "gid_ranges": [[8500, 8599]] }),
        )
        .await
        .ok()
        .id();
    let stranger = t.machine_token(other, "x").await;
    t.post(&format!("/sync/v1/homes/{bob}"), &stranger, json!({ "ok": true }))
        .await
        .is(404);

    // an admin asks again, for a failed one or one from before; not the user
    t.post(&format!("{users}/{carol}/home"), &alice_s, json!({}))
        .await
        .is(403);
    let r = t.post(&format!("{users}/{alice}/home"), &t.root, json!({})).await.ok();
    assert_eq!(r.body["home_state"], "pending");
    t.post(&format!("{users}/{carol}/home"), &t.root, json!({})).await.ok();
    assert_eq!(order().await["homes"].as_array().unwrap().len(), 2);
    t.post(
        &format!("/sync/v1/homes/{alice}"),
        &machine,
        json!({ "ok": true, "existed": true }),
    )
    .await
    .is(204);
    let shown = t.get(&format!("{users}/{alice}"), &t.root).await.ok().body;
    assert_eq!(shown["home_state"], "done");
    assert!(shown["home_message"].as_str().unwrap().contains("left alone"));
}

/// What a node being installed fetches, without a session (DESIGN §6.1).
#[tokio::test]
async fn node_install_files() {
    let t = T::new().await;
    let script = t.get("/install/node.sh", "").await.ok();
    assert!(script.text.contains("portal-agent sync --dry-run"), "{}", script.text);
    let unit = t.get("/install/account-agent.service", "").await.ok();
    assert!(unit.text.contains("ExecStart=/usr/local/bin/portal-agent sync"));
    t.get("/install/account-agent.timer", "").await.ok();
    t.get("/install/SHA256SUMS", "").await.ok();
    // Only the three known names; nothing else in or outside the directory.
    t.get("/install/files/passwd", "").await.is(404);
    t.get("/install/files/..%2Fportal.db", "").await.is(404);
    let info = t.get("/api/v1/install", "").await.ok();
    assert!(info.body["files"].is_object());
}

/// The student / employee id: required, a number inside the uid ranges, nobody else's id or
/// uid; on approval it becomes the uid (DESIGN §2.6).
#[tokio::test]
async fn student_ids() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let users = format!("/api/v1/teams/{team}/users");
    // bob: uid 5000, id 5000
    let bob = t.post(&users, &t.root, json!({ "username": "bob" })).await.ok();
    assert_eq!(
        (bob.body["uid"].clone(), bob.body["student_id"].clone()),
        (json!(5000), json!("5000"))
    );
    // by hand: required, a number, in range, not taken
    for (sid, status) in [("", 422), ("R12922001", 422), ("4999", 422), ("5000", 409)] {
        let r = t
            .post(&users, &t.root, json!({ "username": "zed", "student_id": sid }))
            .await;
        assert_eq!(r.status, status, "{sid}: {}", r.body);
    }
    // an id is kept for its owner: the next automatic uid skips it
    let carol = t
        .post(&users, &t.root, json!({ "username": "carol", "student_id": "5001" }))
        .await
        .ok();
    assert_eq!(carol.body["uid"], 5001);
    let dan = t
        .post(&users, &t.root, json!({ "username": "dan", "student_id": "5100" }))
        .await
        .ok();
    assert_eq!(dan.body["uid"], 5100, "the id is the uid unless one is given");
    let eve = t
        .post(
            &users,
            &t.root,
            json!({ "username": "eve", "student_id": "5200", "uid": 5002 }),
        )
        .await
        .ok();
    assert_eq!(eve.body["uid"], 5002);
    let erin = t.post(&users, &t.root, json!({ "username": "erin" })).await.ok();
    assert_eq!(erin.body["uid"], 5003);
    // an automatic uid skips numbers kept as somebody's id
    let fred = t
        .call(
            "POST",
            &users,
            &t.root,
            json!({ "username": "fred", "student_id": "5004", "uid": 5010 }),
        )
        .await;
    assert_eq!(fred.status, 201);
    let gus = t
        .call(
            "POST",
            &users,
            &t.root,
            json!({ "username": "gus", "student_id": "5300", "uid": 5005 }),
        )
        .await;
    assert_eq!(gus.status, 201);
    t.patch(&format!("{users}/{}", gus.id()), &t.root, json!({ "student_id": "x" }))
        .await
        .is(422);

    // editing: a changed id is checked, an unchanged or empty-from-import one is not
    let dan_url = format!("{users}/{}", dan.id());
    t.patch(&dan_url, &t.root, json!({ "student_id": "5001" }))
        .await
        .is(409);
    t.patch(&dan_url, &t.root, json!({ "student_id": "" })).await.is(422);
    t.patch(&dan_url, &t.root, json!({ "student_id": "5100", "full_name": "Dan" }))
        .await
        .ok();
    let sheet = json!({ "source": "sheet", "sheet": "Username\tYour Name\nfay\tFay\n", "target": "user_only" });
    t.commit(team, sheet, None).await.ok();
    let list = t.get(&users, &t.root).await.ok().body;
    let fay = list
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "fay")
        .unwrap()["id"]
        .clone();
    t.patch(&format!("{users}/{fay}"), &t.root, json!({ "full_name": "Fay Lin" }))
        .await
        .ok();

    // registration: the same checks, plus requests still waiting; approval takes it as uid
    let url = format!("/api/v1/register/{team}");
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "registration_mode": "approval" }),
    )
    .await
    .ok();
    let mut app = application("grace");
    app["student_id"] = json!("5100");
    t.post(&url, "", app.clone()).await.is(409);
    app["student_id"] = json!("6000");
    t.post(&url, "", app.clone()).await.is(422);
    app["student_id"] = json!("5555");
    let r = t.post(&url, "", app.clone()).await.is(201);
    let request = r.body["request"]["id"].as_i64().unwrap();
    let mut other = application("henry");
    other["student_id"] = json!("5555");
    t.post(&url, "", other).await.is(409);
    let done = t
        .post(
            &format!("/api/v1/teams/{team}/registrations/{request}"),
            &t.root,
            json!({ "action": "approve" }),
        )
        .await
        .ok();
    assert_eq!(done.body["uid"], 5555);
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn keys(v: &Value, field: &str) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x[field].as_str().unwrap().to_string())
        .collect()
}

/// An org with an identity range and two identities: `phd` (not public) and `ms` (public).
async fn identities(t: &T, org: i64) -> (i64, i64) {
    let range = format!("/api/v1/orgs/{org}/identity-range");
    let list = format!("/api/v1/orgs/{org}/identities");
    // the gids come from the org's range, which may not overlap a team's
    t.post(
        &list,
        &t.root,
        json!({ "key": "phd", "name_zh": "博士生", "name_en": "PhD student" }),
    )
    .await
    .is(409);
    t.put(&range, &t.root, json!({ "range": [5500, 10099] })).await.is(409);
    t.put(&range, &t.root, json!({ "range": [10000, 10099] })).await.ok();
    let phd = t
        .post(
            &list,
            &t.root,
            json!({ "key": "phd", "name_zh": "博士生", "name_en": "PhD student" }),
        )
        .await
        .is(201);
    assert_eq!(phd.body["gid"], 10000);
    let ms = t
        .post(
            &list,
            &t.root,
            json!({ "key": "ms", "name_zh": "碩士生", "name_en": "Master's student", "public": true }),
        )
        .await
        .is(201);
    assert_eq!(ms.body["gid"], 10001);
    (phd.id(), ms.id())
}

/// Identities are the org admin's; each has its own admins for its members, apart from team
/// admins, who get nothing extra (§2.11). Public ones can be asked for.
#[tokio::test]
async fn identities_and_who_manages_them() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    let (_, bob) = t.member(team, "bob").await;
    let (_, dave) = t.member(team, "dave").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    let (phd, ms) = identities(&t, org).await;
    let list = format!("/api/v1/orgs/{org}/identities");
    t.post(
        &list,
        &t.root,
        json!({ "key": "Bad Key", "name_zh": "x", "name_en": "x" }),
    )
    .await
    .is(422);
    t.post(
        &format!("/api/v1/teams/{team}/groups"),
        &t.root,
        json!({ "name": "id-phd" }),
    )
    .await
    .is(422);

    // a team admin cannot make identities, and sees only the public one
    t.post(&list, &tad, json!({ "key": "x", "name_zh": "x", "name_en": "x" }))
        .await
        .is(403);
    assert_eq!(keys(&t.get(&list, &tad).await.ok().body["identities"], "key"), ["ms"]);
    t.get(&format!("/api/v1/identities/{phd}"), &tad).await.is(404);
    t.put(&format!("/api/v1/identities/{phd}/members/bob"), &tad, json!({}))
        .await
        .is(404);
    t.put(&format!("/api/v1/identities/{ms}/members/bob"), &tad, json!({}))
        .await
        .is(403);

    // the identity's admin manages its members
    t.put(
        &format!("/api/v1/identities/{phd}/admins"),
        &alice,
        json!({ "accounts": ["alice"] }),
    )
    .await
    .is(403);
    t.put(
        &format!("/api/v1/identities/{phd}/admins"),
        &t.root,
        json!({ "accounts": ["alice"] }),
    )
    .await
    .ok();
    let alice_sees = t.get(&format!("/api/v1/identities/{phd}"), &alice).await.ok().body;
    assert_eq!(alice_sees["admins"], json!(["alice"]));
    let later = unix_now() + 30 * 86_400;
    t.put(
        &format!("/api/v1/identities/{phd}/members/bob"),
        &alice,
        json!({ "expires_at": unix_now() - 10 }),
    )
    .await
    .is(422);
    t.put(
        &format!("/api/v1/identities/{phd}/members/bob"),
        &alice,
        json!({ "expires_at": later, "note": "graduates in January" }),
    )
    .await
    .is(204);
    let members = t
        .get(&format!("/api/v1/identities/{phd}/members"), &alice)
        .await
        .ok()
        .body;
    assert_eq!(members[0]["login"], "bob");
    assert_eq!(members[0]["expires_at"], later);
    t.get(&format!("/api/v1/identities/{phd}/members"), &bob).await.is(403);
    let me = t.get("/api/v1/me", &bob).await.ok().body;
    assert_eq!(me["identities"], json!([phd]));
    let notes = t.get("/api/v1/me/notifications", &bob).await.ok().body;
    assert_eq!(notes["items"][0]["kind"], "identity.added");
    let bob_list = t.get(&list, &bob).await.ok().body;
    assert_eq!(keys(&bob_list["identities"], "key"), ["ms", "phd"]);
    assert_eq!(bob_list["identities"][1]["member"], true);

    // asking for a public one; a private one is unknown to whoever is not in it
    t.post(&format!("/api/v1/identities/{phd}/requests"), &dave, json!({}))
        .await
        .is(404);
    let asked = t
        .post(
            &format!("/api/v1/identities/{ms}/requests"),
            &dave,
            json!({ "note": "M1" }),
        )
        .await
        .is(201)
        .id();
    t.post(&format!("/api/v1/identities/{ms}/requests"), &dave, json!({}))
        .await
        .is(409);
    let mine = t.get("/api/v1/me/identities", &dave).await.ok().body;
    assert_eq!(mine["requests"][0]["status"], "pending");
    assert_eq!(mine["open"], json!([]));
    let todo = t.get("/api/v1/me/todo", &t.root).await.ok().body;
    assert_eq!(todo["items"][0]["kind"], "identity");
    assert_eq!(todo["items"][0]["detail"]["note"], "M1");
    let told = t.get("/api/v1/me/notifications", &t.root).await.ok().body;
    assert_eq!(
        (&told["items"][0]["kind"], &told["items"][0]["data"]["login"]),
        (&json!("identity.asked"), &json!("dave"))
    );
    assert_eq!(t.get("/api/v1/me/todo", &alice).await.ok().body["items"], json!([]));
    t.post(&format!("/api/v1/identity-requests/{asked}/approve"), &alice, json!({}))
        .await
        .is(403);
    t.post(
        &format!("/api/v1/identity-requests/{asked}/approve"),
        &t.root,
        json!({}),
    )
    .await
    .is(204);
    let mine = t.get("/api/v1/me/identities", &dave).await.ok().body;
    assert_eq!(mine["held"][0]["key"], "ms");
    assert_eq!(t.get("/api/v1/me", &dave).await.ok().body["identities"], json!([ms]));

    // an identity without resources goes; members and requests go with it
    t.delete(&format!("/api/v1/identities/{ms}"), &tad).await.is(403);
    t.delete(&format!("/api/v1/identities/{ms}"), &t.root).await.is(204);
    assert_eq!(t.get("/api/v1/me", &dave).await.ok().body["identities"], json!([]));
}

/// The registration form offers public identities only; what is asked for is decided by the
/// identity's admins, and goes away with a rejected registration (§2.7, §2.11).
#[tokio::test]
async fn registration_asks_for_identities() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "registration_mode": "approval" }),
    )
    .await
    .ok();
    let (_, ms) = identities(&t, org).await;
    let url = format!("/api/v1/register/{team}");
    let form = t.get(&url, "").await.ok().body;
    assert_eq!(keys(&form["identities"], "key"), ["ms"]);
    assert!(form["identities"][0].get("gid").is_none());

    let mut app = application("carol");
    app["identities"] = json!(["phd"]);
    t.post(&url, "", app.clone()).await.is(422);
    app["identities"] = json!(["ms"]);
    let applied = t.post(&url, "", app).await.is(201);
    let request = applied.body["request"]["id"].as_i64().unwrap();
    let todo = t.get("/api/v1/me/todo", &t.root).await.ok().body;
    let identity = todo["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "identity")
        .unwrap()
        .clone();
    assert_eq!(identity["by"], "carol");
    assert_eq!(identity["detail"]["registration"], request);
    assert_eq!(identity["link"], format!("/identities/{ms}"));

    t.post(
        &format!("/api/v1/teams/{team}/registrations/{request}"),
        &t.root,
        json!({ "action": "reject", "reason": "unknown" }),
    )
    .await
    .ok();
    let todo = t.get("/api/v1/me/todo", &t.root).await.ok().body;
    assert!(todo["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["kind"] != "identity"));
}

/// A mount point of an identity is for its members only: team admins without it do not see
/// it, nor its storages, volumes and usage (§2.11).
#[tokio::test]
async fn mount_points_by_identity() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    let tree = t.tree(team).await;
    let m = t
        .post(
            &format!("/api/v1/teams/{team}/mounts"),
            &t.root,
            json!({ "nfs_host": "10.0.0.7", "nfs_path": "/mnt" }),
        )
        .await
        .is(201)
        .id();
    let (phd, _) = identities(&t, org).await;
    t.patch(&format!("/api/v1/mounts/{m}"), &tad, json!({ "identity": phd }))
        .await
        .is(403);
    t.patch(&format!("/api/v1/mounts/{m}"), &t.root, json!({ "identity": phd }))
        .await
        .ok();
    let storage = tree.storage;
    let dataset = tree.dataset;
    for who in [&tad, &alice] {
        assert_eq!(
            t.get(&format!("/api/v1/teams/{team}/mounts"), who).await.ok().body,
            json!([])
        );
        assert_eq!(
            t.get(&format!("/api/v1/teams/{team}/storages"), who).await.ok().body,
            json!([])
        );
        t.get(&format!("/api/v1/storages/{storage}"), who).await.is(404);
        t.get(&format!("/api/v1/storages/{storage}/volumes"), who).await.is(404);
        t.get(&format!("/api/v1/volumes/{dataset}"), who).await.is(404);
        t.get(&format!("/api/v1/mounts/{m}/usage"), who).await.is(404);
        t.get(&format!("/api/v1/mounts/{m}/quotas"), who).await.is(404);
        assert_eq!(
            t.get(&format!("/api/v1/teams/{team}/usage"), who).await.ok().body,
            json!([])
        );
    }
    t.get("/api/v1/me/volumes", &alice).await.ok();
    t.post(&tree.code, &alice, json!({ "name": "mine" })).await.is(404);

    // with the identity it is all there again
    t.put(&format!("/api/v1/identities/{phd}/members/tad"), &t.root, json!({}))
        .await
        .is(204);
    assert_eq!(
        t.get(&format!("/api/v1/teams/{team}/mounts"), &tad).await.ok().body[0]["id"],
        m
    );
    t.get(&format!("/api/v1/storages/{storage}"), &tad).await.ok();
    t.get(&format!("/api/v1/volumes/{dataset}"), &tad).await.ok();
    // an identity something belongs to stays
    t.delete(&format!("/api/v1/identities/{phd}"), &t.root).await.is(409);
    t.patch(&format!("/api/v1/mounts/{m}"), &t.root, json!({ "identity": null }))
        .await
        .ok();
    t.get(&format!("/api/v1/storages/{storage}"), &alice).await.ok();
}

/// Nodes report their GPUs, and team-everyone holds a new node and its GPUs for good, as any
/// node was before plans. GPUs taken out of it go to projects by plans: asked for and approved,
/// overlaps shown to whoever decides; taking from a plan is done at once, asking for more waits
/// (§11.2).
#[tokio::test]
async fn gpus_plans_and_the_node_plan() {
    use portal_types::access::{AccessPlan, GpuMode};
    let t = T::new().await;
    let (org, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    t.member(team, "bob").await;
    let (_, carol) = t.member(team, "carol").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    let (phd, ms) = identities(&t, org).await;
    let eg = t.everyone(team).await;
    let node01 = t.machine_token(team, "node01").await;
    let gpu = |i: u32| json!({ "uuid": format!("GPU-{i}"), "index": i, "model": "RTX 2080 Ti", "memory_mb": 11264 });
    t.post(
        "/sync/v1/node",
        &node01,
        json!({ "hostname": "node01", "gpus": [gpu(0), gpu(1), gpu(2)] }),
    )
    .await
    .is(204);
    let nodes = t.get(&format!("/api/v1/teams/{team}/nodes"), &alice).await.ok().body;
    let node = nodes["nodes"][0]["id"].as_i64().unwrap();
    let gpus: Vec<i64> = nodes["nodes"][0]["gpus"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["id"].as_i64().unwrap())
        .collect();
    assert_eq!(gpus.len(), 3);
    let plan =
        || async { serde_json::from_value::<AccessPlan>(t.get("/sync/v1/access", &node01).await.ok().body).unwrap() };
    let p = plan().await;
    assert_eq!(p.users, ["alice", "bob", "carol"]);
    assert_eq!(p.mode, GpuMode::Reserved);
    assert_eq!(p.gpus_at(unix_now())["carol"], ["GPU-0", "GPU-1", "GPU-2"]);
    let everyone = format!("/api/v1/groups/{eg}/plans");
    let mine = t.get(&everyone, &alice).await.ok().body;
    assert_eq!(mine[0]["holder"]["id"], eg);
    assert_eq!(mine[0]["servers"], json!([{ "id": node, "hostname": "node01" }]));
    assert_eq!(mine[0]["holder"]["everyone"], true);
    assert_eq!(mine[0]["end_at"], Value::Null);
    let all = mine[0]["id"].as_i64().unwrap();

    // GPU 2 is for PhD students: the others do not see it, team admins neither
    t.patch(&format!("/api/v1/gpus/{}", gpus[2]), &tad, json!({ "identity": phd }))
        .await
        .is(403);
    t.patch(
        &format!("/api/v1/gpus/{}", gpus[2]),
        &t.root,
        json!({ "identity": phd }),
    )
    .await
    .is(204);
    let seen = t.get(&format!("/api/v1/teams/{team}/nodes"), &alice).await.ok().body;
    assert_eq!(seen["nodes"][0]["gpus"].as_array().unwrap().len(), 2);
    let seen = t.get(&format!("/api/v1/teams/{team}/nodes"), &tad).await.ok().body;
    assert_eq!(seen["nodes"][0]["gpus"].as_array().unwrap().len(), 2);
    // team-everyone's plan has it too: they see the rest of it
    assert_eq!(
        t.get(&everyone, &tad).await.ok().body[0]["gpus"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    t.put(&format!("/api/v1/identities/{phd}/members/tad"), &t.root, json!({}))
        .await
        .is(204);
    t.put(&format!("/api/v1/identities/{phd}/members/bob"), &t.root, json!({}))
        .await
        .is(204);
    // and only gives an identity they hold
    t.patch(&format!("/api/v1/gpus/{}", gpus[0]), &tad, json!({ "identity": ms }))
        .await
        .is(403);
    let at = plan().await.gpus_at(unix_now());
    assert_eq!(at["bob"], ["GPU-0", "GPU-1", "GPU-2"]);
    assert_eq!(at["carol"], ["GPU-0", "GPU-1"]);

    // GPUs 0 and 1 stop being everybody's: whoever approves takes them out of its plan
    let everyone_plan = format!("/api/v1/plans/{all}");
    t.patch(&everyone_plan, &alice, json!({ "gpus": [gpus[2]] }))
        .await
        .is(403);
    // an approver who is not a PhD student sees the plan without GPU 2: what they change of it
    // leaves GPU 2 as it is
    let tim = t.account("tim").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad", "tim"] }),
    )
    .await
    .ok();
    t.patch(&everyone_plan, &tim, json!({ "gpus": [gpus[0], 999] }))
        .await
        .is(404);
    let done = t.patch(&everyone_plan, &tim, json!({ "gpus": [] })).await.ok().body;
    assert_eq!((&done["status"], &done["change"]), (&json!("approved"), &Value::Null));
    let at = plan().await.gpus_at(unix_now());
    assert_eq!(at["bob"], ["GPU-2"]);
    assert!(at["carol"].is_empty());
    let mine = t.get(&everyone, &tad).await.ok().body;
    assert_eq!(mine.as_array().unwrap().len(), 1);
    assert_eq!(
        mine[0]["gpus"],
        json!([{ "id": gpus[2], "node": node, "hostname": "node01", "index": 2 }])
    );

    // a project asks; the plan has it once approved
    let g = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice,
            json!({ "name": "speech" }),
        )
        .await
        .ok()
        .id();
    t.put(
        &format!("/api/v1/groups/{g}/members"),
        &t.root,
        json!({ "users": ["alice", "bob"] }),
    )
    .await
    .ok();
    let now = unix_now();
    let asks = format!("/api/v1/groups/{g}/plans");
    let body = |ids: &[i64], from: i64, until: i64| json!({ "servers": [node], "gpus": ids, "start_at": from, "end_at": until, "purpose": "ASR training" });
    t.post(&asks, &alice, body(&[gpus[2]], now, now + 3600)).await.is(404);
    t.post(&asks, &carol, body(&[gpus[0]], now, now + 3600)).await.is(403);
    // longer than the team's rule lets anybody ask for: turned down on the spot
    let r = t
        .post(&asks, &alice, body(&[gpus[0]], now, now + 40 * 86_400))
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().ends_with("rules: days > 14"));
    let r = t
        .post(&asks, &alice, body(&[gpus[0], gpus[1]], now, now + 3600))
        .await
        .is(201);
    assert_eq!(r.body["status"], "pending");
    let r = r.id();
    // whoever may approve is told; whoever asked is not
    let told = t.get("/api/v1/me/notifications", &tad).await.ok().body;
    assert_eq!(
        (&told["items"][0]["kind"], &told["items"][0]["data"]["by"]),
        (&json!("gpu.asked"), &json!("alice"))
    );
    assert_eq!(
        told["items"][0]["data"]["parts"],
        json!([{ "host": "node01", "gpus": [0, 1] }])
    );
    assert!(t.get("/api/v1/me/notifications", &alice).await.ok().body["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n["kind"] != "gpu.asked"));
    let todo = t.get("/api/v1/me/todo", &t.root).await.ok().body;
    assert_eq!(todo["items"][0]["kind"], "gpu");
    assert_eq!(todo["items"][0]["detail"]["gpus"][1]["index"], 1);
    assert_eq!(todo["items"][0]["detail"]["overlaps"], json!([]));
    assert_eq!(t.get("/api/v1/me/todo", &alice).await.ok().body["items"], json!([]));
    t.post(&format!("/api/v1/plans/{r}/approve"), &alice, json!({}))
        .await
        .is(403);
    t.post(&format!("/api/v1/plans/{r}/approve"), &t.root, json!({}))
        .await
        .is(204);
    let p = plan().await;
    let at = p.gpus_at(now + 60);
    assert_eq!(at["alice"], ["GPU-0", "GPU-1"]);
    assert_eq!(at["bob"], ["GPU-0", "GPU-1", "GPU-2"]);
    assert!(at["carol"].is_empty());
    assert!(p.gpus_at(now + 7200)["alice"].is_empty());
    let sched = t.get(&format!("/api/v1/nodes/{node}/schedule"), &carol).await.ok().body;
    assert_eq!(sched["now"]["alice"], json!(["GPU-0", "GPU-1"]));

    // another project on GPU 1 at the same time: it may share, whoever approves decides,
    // and even a small one does not go through on its own
    t.put(
        &format!("/api/v1/teams/{team}/gpu-settings"),
        &tad,
        json!({ "reject": { "days": 14 }, "accept": { "days": 1, "gpus": 1, "conflicts": 0 } }),
    )
    .await
    .ok();
    let h = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &carol,
            json!({ "name": "vision" }),
        )
        .await
        .ok()
        .id();
    let other = format!("/api/v1/groups/{h}/plans");
    let x = t
        .post(&other, &carol, body(&[gpus[1]], now + 600, now + 1200))
        .await
        .is(201);
    assert_eq!(x.body["status"], "pending");
    let x = x.id();
    let todo = t.get("/api/v1/me/todo", &tad).await.ok().body;
    let item = todo["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == x)
        .unwrap()
        .clone();
    assert_eq!(item["detail"]["overlaps"][0]["holder"]["label"], "speech");
    assert_eq!(
        item["detail"]["overlaps"][0]["gpus"],
        json!([{ "hostname": "node01", "index": 1 }])
    );
    assert_eq!(item["detail"]["overlaps"][0]["people"], 2);
    // the project that has it sees who else asks
    let mine = t.get(&asks, &alice).await.ok().body;
    assert_eq!(mine[0]["overlaps"][0]["state"], "pending");
    t.post(&format!("/api/v1/plans/{x}/approve"), &tad, json!({}))
        .await
        .is(204);
    assert_eq!(plan().await.gpus_at(now + 900)["carol"], ["GPU-1"]);
    // nothing in the way: it does go through on its own
    let free = t
        .post(&other, &carol, body(&[gpus[0]], now + 7200, now + 7800))
        .await
        .is(201);
    assert_eq!(free.body["status"], "approved");

    // more time is a change asked for and decided the same way; the plan goes on meanwhile
    let mine_url = format!("/api/v1/plans/{r}");
    let e = t
        .patch(&mine_url, &alice, json!({ "end_at": now + 7200 }))
        .await
        .ok()
        .body;
    assert_eq!(e["change"]["status"], "pending");
    let e = e["change"]["id"].as_i64().unwrap();
    let listed = t.get(&asks, &alice).await.ok().body;
    assert_eq!(
        (&listed[0]["change"]["id"], &listed[0]["end_at"]),
        (&json!(e), &json!(now + 3600))
    );
    assert_eq!(listed[0]["change"]["end_at"], now + 7200);
    let todo = t.get("/api/v1/me/todo", &tad).await.ok().body;
    let item = todo["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == e)
        .unwrap()
        .clone();
    assert_eq!(
        (&item["detail"]["change_of"], &item["detail"]["plan"]["end_at"]),
        (&json!(r), &json!(now + 3600))
    );
    t.post(&format!("/api/v1/plans/{e}/approve"), &t.root, json!({}))
        .await
        .is(204);
    let listed = t.get(&asks, &alice).await.ok().body;
    assert_eq!(
        (&listed[0]["end_at"], &listed[0]["change"]),
        (&json!(now + 7200), &Value::Null)
    );

    // less is done at once, whoever asks
    let fewer = t
        .patch(
            &mine_url,
            &alice,
            json!({ "gpus": [gpus[0]], "purpose": "ASR, smaller" }),
        )
        .await
        .ok()
        .body;
    assert_eq!((&fewer["status"], &fewer["change"]), (&json!("approved"), &Value::Null));
    assert_eq!(plan().await.gpus_at(now + 60)["alice"], ["GPU-0"]);
    // its start stays once it has started
    t.patch(&mine_url, &alice, json!({ "start_at": now + 600 }))
        .await
        .is(422);

    // the project stays while it holds GPUs
    t.delete(&format!("/api/v1/groups/{g}"), &t.root).await.is(409);
    t.post(&format!("/api/v1/plans/{r}/end"), &alice, json!({}))
        .await
        .is(204);
    assert!(plan().await.grants.iter().all(|x| x.id != r));
    t.patch(&mine_url, &alice, json!({ "end_at": now + 9000 }))
        .await
        .is(409);

    // the same machine installed again, with a new token, keeps its node and plans
    let again = t.machine_token(team, "node01-new").await;
    t.post(
        "/sync/v1/node",
        &again,
        json!({ "hostname": "node01", "gpus": [gpu(0), gpu(1), gpu(2)] }),
    )
    .await
    .is(204);
    let nodes = t.get(&format!("/api/v1/teams/{team}/nodes"), &tad).await.ok().body;
    assert_eq!(nodes["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(t.get(&everyone, &tad).await.ok().body.as_array().unwrap().len(), 1);

    // the agent's watch tells it when the plan changed
    let r = t.get("/sync/v1/access", &again).await.ok();
    let tag = r.headers[ETAG].to_str().unwrap().trim_matches('"').to_string();
    let w = t
        .get(&format!("/sync/v1/watch?accounts=x&nodes=y&access={tag}"), &again)
        .await
        .ok();
    assert_eq!(w.body["access"], tag);
}

/// The request rules (§11.2): what is over a ticked reject item is turned down on the spot, else
/// what is within every ticked accept item goes through on its own, else it waits; the plan
/// dialog asks the same before sending. Plans and GPUs carry tags the items count by, the GPUs a
/// requester has add up across plans, and members given the entitlement `plans` ask for their
/// project too. Whoever approves is not held to the rules.
#[tokio::test]
async fn request_rules_and_tags() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    let (_, bob) = t.member(team, "bob").await;
    let (_, carol) = t.member(team, "carol").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    let eg = t.everyone(team).await;
    let node01 = t.machine_token(team, "node01").await;
    let gpu = |i: u32| json!({ "uuid": format!("GPU-{i}"), "index": i, "model": "RTX 3090", "memory_mb": 24576 });
    t.post(
        "/sync/v1/node",
        &node01,
        json!({ "hostname": "node01", "gpus": [gpu(0), gpu(1), gpu(2), gpu(3)] }),
    )
    .await
    .is(204);
    let nodes_url = format!("/api/v1/teams/{team}/nodes");
    let nodes = t.get(&nodes_url, &alice).await.ok().body;
    let node = nodes["nodes"][0]["id"].as_i64().unwrap();
    let gpus: Vec<i64> = nodes["nodes"][0]["gpus"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["id"].as_i64().unwrap())
        .collect();
    // a new team turns down what is longer than the old default, and approves nothing alone
    assert_eq!(nodes["rules"], json!({ "reject": { "days": 14 }, "accept": {} }));
    assert_eq!(nodes["rule_items"]["reject"][1], "personal");
    assert!(nodes["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["name"] == "shareable" && x["on"] == "plan" && x["set_by"] == "holder"));
    // nobody's GPUs to begin with
    let all = t.get(&format!("/api/v1/groups/{eg}/plans"), &tad).await.ok().body[0]["id"]
        .as_i64()
        .unwrap();
    t.patch(&format!("/api/v1/plans/{all}"), &tad, json!({ "gpus": [] }))
        .await
        .ok();

    // team admins tick the items; each in its own list
    let rules_url = format!("/api/v1/teams/{team}/gpu-settings");
    let rules = json!({
        "reject": { "days": 28, "personal": 0, "unshared_conflicts": 0 },
        "accept": { "days": 2, "gpus": 2, "requester_gpus": 2, "conflicts": 0, "review_gpus": 0 },
    });
    t.put(&rules_url, &alice, rules.clone()).await.is(403);
    t.put(&rules_url, &tad, json!({ "reject": { "conflicts": 0 } }))
        .await
        .is(422);
    t.put(&rules_url, &tad, json!({ "reject": { "weeks": 1 } }))
        .await
        .is(422);
    assert_eq!(t.put(&rules_url, &tad, rules.clone()).await.ok().body, rules);

    // and tag GPUs: GPU 2 always needs somebody to look
    let g2 = format!("/api/v1/gpus/{}", gpus[2]);
    t.patch(&g2, &alice, json!({ "tags": ["require-review"] }))
        .await
        .is(403);
    t.patch(&g2, &tad, json!({ "tags": ["shareable"] })).await.is(422);
    t.patch(&g2, &tad, json!({ "tags": ["require-review"] })).await.is(204);
    let nodes = t.get(&nodes_url, &alice).await.ok().body;
    assert_eq!(nodes["nodes"][0]["gpus"][2]["tags"], json!(["require-review"]));
    assert_eq!(nodes["nodes"][0]["gpus"][2]["identity"], Value::Null);

    let project = |name: &'static str, s: String| {
        let t = &t;
        async move {
            t.post(&format!("/api/v1/teams/{team}/groups"), &s, json!({ "name": name }))
                .await
                .ok()
                .id()
        }
    };
    let speech_id = project("speech", alice.clone()).await;
    let speech = format!("/api/v1/groups/{speech_id}/plans");
    let vision = format!("/api/v1/groups/{}/plans", project("vision", bob.clone()).await);
    let now = unix_now();
    let body =
        |ids: &[i64], until: Option<i64>| json!({ "servers": [node], "gpus": ids, "start_at": now, "end_at": until });
    let check = |url: &str| format!("{url}/check");

    // what sending would do is known before sending
    let c = t
        .post(&check(&speech), &alice, body(&[gpus[0]], Some(now + 86_400)))
        .await
        .ok()
        .body;
    assert_eq!(c, json!({ "outcome": "accept", "items": [] }));
    let c = t
        .post(&check(&speech), &alice, body(&[gpus[0]], Some(now + 30 * 86_400)))
        .await
        .ok()
        .body;
    assert_eq!(
        (&c["outcome"], &c["items"][0]["measure"], &c["items"][0]["limit"]),
        (&json!("reject"), &json!("days"), &json!(28))
    );
    t.post(&check(&speech), &carol, body(&[gpus[0]], None)).await.is(403);
    assert_eq!(t.get(&speech, &alice).await.ok().body, json!([]));

    // small and in nobody's way: through on its own
    let r = t
        .post(&speech, &alice, body(&[gpus[0]], Some(now + 86_400)))
        .await
        .is(201);
    assert_eq!(r.body["status"], "approved");
    let first = r.id();
    // a GPU that requires review, more than two days, no end: somebody looks
    for b in [
        body(&[gpus[2]], Some(now + 86_400)),
        body(&[gpus[1]], Some(now + 3 * 86_400)),
        body(&[gpus[1]], None),
    ] {
        let r = t.post(&speech, &alice, b).await.is(201);
        assert_eq!(r.body["status"], "pending");
        t.post(&format!("/api/v1/plans/{}/withdraw", r.id()), &alice, json!({}))
            .await
            .is(204);
    }
    // too long, or for somebody's own group: turned down, nothing kept
    let r = t
        .post(&speech, &alice, body(&[gpus[1]], Some(now + 30 * 86_400)))
        .await
        .is(409);
    assert_eq!(r.body["error"], "conflict: turned down by the team's rules: days > 28");
    let mine = t.get(&format!("/api/v1/teams/{team}/groups"), &alice).await.ok().body;
    let own = mine
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["kind"] == "user" && g["name"] == "alice")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let personal = format!("/api/v1/groups/{own}/plans");
    let r = t
        .post(&personal, &alice, body(&[gpus[1]], Some(now + 3600)))
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().ends_with("rules: personal > 0"));
    assert_eq!(t.get(&speech, &alice).await.ok().body.as_array().unwrap().len(), 4);

    // the GPUs a requester has add up across plans: a second one still goes through, a third
    // does not, however small each is
    let r = t
        .post(&speech, &alice, body(&[gpus[1]], Some(now + 86_400)))
        .await
        .is(201);
    assert_eq!(r.body["status"], "approved");
    let c = t
        .post(&check(&speech), &alice, body(&[gpus[3]], Some(now + 3600)))
        .await
        .ok()
        .body;
    assert_eq!(
        c,
        json!({ "outcome": "review", "items": [{ "measure": "requester_gpus", "limit": 2, "value": 3.0 }] })
    );
    // somebody else may ask for the project: a member given the entitlement, by their own count
    t.put(
        &format!("/api/v1/groups/{speech_id}/planners"),
        &alice,
        json!({ "users": ["bob"] }),
    )
    .await
    .is(422);
    t.put(
        &format!("/api/v1/groups/{speech_id}/members"),
        &t.root,
        json!({ "users": ["alice", "bob", "carol"] }),
    )
    .await
    .ok();
    t.post(&speech, &bob, body(&[gpus[3]], Some(now + 3600))).await.is(403);
    t.put(
        &format!("/api/v1/groups/{speech_id}/planners"),
        &bob,
        json!({ "users": ["bob"] }),
    )
    .await
    .is(403);
    let d = t
        .put(
            &format!("/api/v1/groups/{speech_id}/planners"),
            &alice,
            json!({ "users": ["bob"] }),
        )
        .await
        .ok()
        .body;
    assert_eq!(d["planners"], json!(["bob"]));
    let me = t.get("/api/v1/me", &bob).await.ok().body;
    assert!(me["plans_of"].as_array().unwrap().contains(&json!(speech_id)));
    let r = t.post(&speech, &bob, body(&[gpus[3]], Some(now + 3600))).await.is(201);
    assert_eq!(r.body["status"], "approved");
    let bobs = r.id();
    t.post(&speech, &carol, body(&[gpus[3]], Some(now + 3600)))
        .await
        .is(403);

    // in the way of speech's plan, which does not share: turned down
    let r = t.post(&vision, &bob, body(&[gpus[0]], Some(now + 3600))).await.is(409);
    assert!(r.body["error"]
        .as_str()
        .unwrap()
        .ends_with("rules: unshared_conflicts > 0"));
    // once it shares (in force at once: it asks for nothing more), the overlap is looked at
    let first_url = format!("/api/v1/plans/{first}");
    let c = t
        .post(&check(&first_url), &alice, json!({ "tags": ["shareable"] }))
        .await
        .ok()
        .body;
    assert_eq!(c["outcome"], "in_force");
    let done = t
        .patch(&first_url, &alice, json!({ "tags": ["shareable"] }))
        .await
        .ok()
        .body;
    assert_eq!((&done["status"], &done["change"]), (&json!("approved"), &Value::Null));
    assert_eq!(
        t.post(&check(&first_url), &alice, json!({ "tags": ["shareable"] }))
            .await
            .ok()
            .body["outcome"],
        "unchanged"
    );
    t.patch(&first_url, &alice, json!({ "tags": ["exclusive"] }))
        .await
        .is(422);
    let c = t
        .post(&check(&vision), &bob, body(&[gpus[0]], Some(now + 3600)))
        .await
        .ok()
        .body;
    assert_eq!(
        c["items"],
        json!([{ "measure": "conflicts", "limit": 0, "value": 1.0 }])
    );
    let r = t.post(&vision, &bob, body(&[gpus[0]], Some(now + 3600))).await.is(201);
    assert_eq!(r.body["status"], "pending");
    let listed = t.get(&speech, &alice).await.ok().body;
    let first_seen = listed.as_array().unwrap().iter().find(|x| x["id"] == first).unwrap();
    assert_eq!(first_seen["tags"], json!(["shareable"]));

    // more than a plan has goes by the same rules: too long is turned down and the plan stays;
    // within them it goes through on its own, counted for whoever asked for the plan
    let r = t
        .patch(&first_url, &alice, json!({ "end_at": now + 40 * 86_400 }))
        .await
        .is(409);
    assert!(r.body["error"].as_str().unwrap().ends_with("rules: days > 28"));
    let longer = json!({ "end_at": now + 2 * 86_400 });
    assert_eq!(
        t.post(&check(&first_url), &bob, longer.clone()).await.ok().body["outcome"],
        "accept"
    );
    let r = t.patch(&first_url, &bob, longer).await.ok().body;
    assert_eq!((&r["status"], &r["change"]), (&json!("approved"), &Value::Null));
    let listed = t.get(&speech, &alice).await.ok().body;
    let first_seen = listed.as_array().unwrap().iter().find(|x| x["id"] == first).unwrap();
    assert_eq!(first_seen["end_at"], now + 2 * 86_400);
    // a member who leaves loses it, and what they asked for stays the project's
    t.put(
        &format!("/api/v1/groups/{speech_id}/members"),
        &alice,
        json!({ "users": ["alice", "carol"] }),
    )
    .await
    .ok();
    let d = t.get(&format!("/api/v1/groups/{speech_id}"), &alice).await.ok().body;
    assert_eq!(d["planners"], json!([]));
    t.post(&format!("/api/v1/plans/{bobs}/end"), &bob, json!({}))
        .await
        .is(403);

    // whoever approves is not held to the rules
    let c = t
        .post(&check(&personal), &tad, body(&[gpus[0], gpus[2]], None))
        .await
        .ok()
        .body;
    assert_eq!(c["outcome"], "in_force");
    let r = t.post(&personal, &tad, body(&[gpus[0], gpus[2]], None)).await.is(201);
    assert_eq!(r.body["status"], "approved");
}

/// Whoever approves gives at once, and may leave the end out: a service's GPUs belong to the
/// project that runs it, once they are no longer everybody's. Anybody may ask for no end, and
/// that always waits for whoever approves (§11.2).
#[tokio::test]
async fn gpus_allocated_with_no_end() {
    use portal_types::access::AccessPlan;
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    t.member(team, "bob").await;
    t.member(team, "carol").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    let eg = t.everyone(team).await;
    let node05 = t.machine_token(team, "node05").await;
    let gpu = |i: u32| json!({ "uuid": format!("GPU-{i}"), "index": i, "model": "Tesla P40", "memory_mb": 23040 });
    t.post(
        "/sync/v1/node",
        &node05,
        json!({ "hostname": "node05", "gpus": [gpu(0), gpu(1), gpu(2)] }),
    )
    .await
    .is(204);
    let nodes = t.get(&format!("/api/v1/teams/{team}/nodes"), &tad).await.ok().body;
    let node = nodes["nodes"][0]["id"].as_i64().unwrap();
    let gpus: Vec<i64> = nodes["nodes"][0]["gpus"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["id"].as_i64().unwrap())
        .collect();
    let everyone = format!("/api/v1/groups/{eg}/plans");
    let all = t.get(&everyone, &tad).await.ok().body[0]["id"].as_i64().unwrap();
    t.patch(&format!("/api/v1/plans/{all}"), &tad, json!({ "gpus": [gpus[2]] }))
        .await
        .ok();
    let g = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice,
            json!({ "name": "lab-admin" }),
        )
        .await
        .ok()
        .id();
    t.put(
        &format!("/api/v1/groups/{g}/members"),
        &t.root,
        json!({ "users": ["alice", "bob"] }),
    )
    .await
    .ok();
    let asks = format!("/api/v1/groups/{g}/plans");
    let now = unix_now();
    t.put(
        &format!("/api/v1/teams/{team}/gpu-settings"),
        &tad,
        json!({ "reject": { "days": 14 }, "accept": { "days": 30, "gpus": 4, "conflicts": 0 } }),
    )
    .await
    .ok();
    let service = json!({ "servers": [node], "gpus": [gpus[0], gpus[1]], "start_at": now, "end_at": null,
                          "purpose": "ASR, TTS" });

    // the project's owner may ask for no end, and it waits even where small ones go through
    let asked = t.post(&asks, &alice, service.clone()).await.is(201);
    assert_eq!(asked.body["status"], "pending");
    t.post(&format!("/api/v1/plans/{}/withdraw", asked.id()), &alice, json!({}))
        .await
        .is(204);
    let far = json!({ "servers": [node], "gpus": [gpus[0]], "start_at": now, "end_at": 253_402_300_799_i64 });
    t.post(&asks, &tad, far).await.is(422);
    // whoever approves gives it at once
    let r = t.post(&asks, &tad, service.clone()).await.is(201);
    assert_eq!(r.body["status"], "approved");
    assert_eq!(r.body["end_at"], Value::Null);
    let r = r.id();
    let mine = t.get(&asks, &alice).await.ok().body;
    let mine = mine.as_array().unwrap().iter().find(|x| x["id"] == r).unwrap().clone();
    assert_eq!(mine["state"], "active");
    assert_eq!(mine["end_at"], Value::Null);
    assert_eq!(mine["overlaps"], json!([]));
    let told = t.get("/api/v1/me/notifications", &alice).await.ok().body;
    assert_eq!(told["items"][0]["kind"], "gpu.allocated");
    assert_eq!(told["items"][0]["data"]["by"], "tad");

    // the plan gives them to the project only, for good
    let p = serde_json::from_value::<AccessPlan>(t.get("/sync/v1/access", &node05).await.ok().body).unwrap();
    let ten_years = p.gpus_at(now + 10 * 365 * 86_400);
    assert_eq!(ten_years["bob"], ["GPU-0", "GPU-1", "GPU-2"]);
    assert_eq!(ten_years["carol"], ["GPU-2"]);

    // asking for another GPU is a change that waits; the plan goes on as it is
    let more = t
        .patch(
            &format!("/api/v1/plans/{r}"),
            &alice,
            json!({ "gpus": [gpus[0], gpus[1], gpus[2]] }),
        )
        .await
        .ok()
        .body;
    assert_eq!(more["change"]["status"], "pending");
    let p = serde_json::from_value::<AccessPlan>(t.get("/sync/v1/access", &node05).await.ok().body).unwrap();
    assert_eq!(p.gpus_at(now + 60)["carol"], ["GPU-2"]);
    t.post(
        &format!("/api/v1/plans/{}/withdraw", more["change"]["id"]),
        &alice,
        json!({}),
    )
    .await
    .is(204);
    assert_eq!(
        t.get(&asks, &alice)
            .await
            .ok()
            .body
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == r)
            .unwrap()["change"],
        Value::Null
    );
    t.delete(&format!("/api/v1/groups/{g}"), &t.root).await.is(409);

    // until it is ended
    t.post(&format!("/api/v1/plans/{r}/end"), &alice, json!({}))
        .await
        .is(204);
    let p = serde_json::from_value::<AccessPlan>(t.get("/sync/v1/access", &node05).await.ok().body).unwrap();
    assert!(p.grants.iter().all(|x| x.id != r));
    let list = t.get(&asks, &alice).await.ok().body;
    assert!(list
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["id"] == r && x["state"] == "released"));
}

/// Logging in goes by plans too, and the identity on top: a node nobody holds is closed, a user's
/// own group holds it for that user, and a plan that starts later lets them in then, when the
/// minute's round moves the serial (§11.1).
#[tokio::test]
async fn plans_for_logging_in() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    let (_, bob) = t.member(team, "bob").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    let eg = t.everyone(team).await;
    let n = t.machine_token(team, "cpu01").await;
    t.post("/sync/v1/node", &n, json!({ "hostname": "cpu01", "gpus": [] }))
        .await
        .is(204);
    let node = t.get(&format!("/api/v1/teams/{team}/nodes"), &tad).await.ok().body["nodes"][0]["id"]
        .as_i64()
        .unwrap();
    let only = || async { t.get("/sync/v1/snapshot", &n).await.ok().body["machines"]["cpu01"]["only"].clone() };
    // team-everyone holds a new node: everybody, so no list
    assert_eq!(only().await, Value::Null);

    // as for any group: its members do not ask for it or give to it, whoever approves does
    let everyone = format!("/api/v1/groups/{eg}/plans");
    let now = unix_now();
    let login = |from: i64, until: Option<i64>| json!({ "servers": [node], "start_at": from, "end_at": until });
    t.post(&everyone, &alice, login(now, None)).await.is(403);
    t.post(&everyone, &alice, login(now, Some(now + 3600))).await.is(403);
    // the servers page tells each viewer whether they log in; one without a user is told nothing
    let sched = format!("/api/v1/nodes/{node}/schedule");
    let you = |who: &'static str| {
        let sched = sched.clone();
        let t = &t;
        let token = match who {
            "alice" => alice.clone(),
            _ => tad.clone(),
        };
        async move { t.get(&sched, &token).await.ok().body["you"].clone() }
    };
    assert_eq!(you("alice").await["login"], true);
    assert_eq!(you("alice").await["username"], "alice");
    assert_eq!(you("tad").await, Value::Null);
    // released, nobody logs in
    let all = t.get(&everyone, &tad).await.ok().body[0]["id"].as_i64().unwrap();
    t.post(&format!("/api/v1/plans/{all}/end"), &alice, json!({}))
        .await
        .is(403);
    t.post(&format!("/api/v1/plans/{all}/end"), &tad, json!({}))
        .await
        .is(204);
    assert_eq!(only().await, json!([]));
    assert_eq!(you("alice").await["login"], false);

    // alice asks for herself, in her own group, from a little later
    let mine = t.get(&format!("/api/v1/teams/{team}/groups"), &alice).await.ok().body;
    let own = mine
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["kind"] == "user" && g["name"] == "alice")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let asks = format!("/api/v1/groups/{own}/plans");
    t.post(&asks, &bob, login(now + 2, Some(now + 3600))).await.is(403);
    let r = t.post(&asks, &alice, login(now + 2, Some(now + 3600))).await.is(201);
    assert_eq!(r.body["status"], "pending");
    t.post(&format!("/api/v1/plans/{}/approve", r.id()), &tad, json!({}))
        .await
        .is(204);
    let snap = t.get("/sync/v1/snapshot", &n).await.ok().body;
    assert_eq!(snap["machines"]["cpu01"]["only"], json!([]));
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    t.app.write(portal_core::service::GpuService::tick).await.unwrap();
    let later = t.get("/sync/v1/snapshot", &n).await.ok().body;
    assert!(later["serial"].as_u64().unwrap() > snap["serial"].as_u64().unwrap());
    assert_eq!(later["machines"]["cpu01"]["only"], json!(["alice"]));
    assert_eq!(you("alice").await["login"], true);

    // a node of an identity: the claim and the identity both
    let (phd, _) = identities(&t, org).await;
    t.patch(&format!("/api/v1/nodes/{node}"), &t.root, json!({ "identity": phd }))
        .await
        .ok();
    assert_eq!(only().await, json!([]));
    t.put(&format!("/api/v1/identities/{phd}/members/alice"), &t.root, json!({}))
        .await
        .is(204);
    assert_eq!(only().await, json!(["alice"]));
    assert_eq!(you("alice").await["login"], true);
}

/// Browser notifications (DESIGN §2.10): a browser is allowed with the server's key; the
/// notifications of its account, and only of accounts with a browser, wait to be sent to it.
#[tokio::test]
async fn browser_notifications() {
    use ring::agreement;
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    let (_, bob) = t.member(team, "bob").await;
    let key = t.get("/api/v1/push/key", &alice).await.ok().body["key"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(crate::push::unb64url(&key).unwrap().len(), 65);
    assert_eq!(
        t.get("/api/v1/push/key", &bob).await.ok().body["key"],
        key,
        "one key for all"
    );
    t.get("/api/v1/push/key", "").await.is(401);

    let rng = ring::rand::SystemRandom::new();
    let browser = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
    let p256dh = crate::push::b64url(browser.compute_public_key().unwrap().as_ref());
    let auth = crate::push::b64url(&[9u8; 16]);
    let sub = |endpoint: &str, p: &str, lang: &str| {
        json!({ "endpoint": endpoint, "keys": { "p256dh": p, "auth": auth }, "lang": lang,
                "origin": "https://portal.example.edu", "expirationTime": null })
    };
    let endpoint = "https://fcm.googleapis.com/fcm/send/abc:def";
    // only a browser maker's push service: nothing inside the network
    for bad in [
        "https://10.0.0.10/push",
        "http://fcm.googleapis.com/x",
        "https://fcm.googleapis.com.example.edu/x",
    ] {
        t.put("/api/v1/me/push", &alice, sub(bad, &p256dh, "zh")).await.is(422);
    }
    t.put("/api/v1/me/push", &alice, sub(endpoint, &auth, "zh"))
        .await
        .is(422);
    t.put("/api/v1/me/push", &alice, sub(endpoint, &p256dh, "fr"))
        .await
        .is(422);
    t.put("/api/v1/me/push", &alice, sub(endpoint, &p256dh, "en"))
        .await
        .is(204);
    t.put("/api/v1/me/push", &alice, sub(endpoint, &p256dh, "zh"))
        .await
        .is(204);
    let account = |name: &'static str| {
        let t = &t;
        async move {
            t.get("/api/v1/accounts", &t.root)
                .await
                .ok()
                .body
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["login"] == name)
                .unwrap()["id"]
                .as_i64()
                .unwrap()
        }
    };
    let alice_id = portal_core::entity::AccountId(account("alice").await);
    let subs = t
        .app
        .read(move |cx| cx.store.push_subscriptions(alice_id))
        .await
        .unwrap();
    assert_eq!(
        (subs.len(), subs[0].lang.as_str(), subs[0].origin.as_str()),
        (1, "zh", "https://portal.example.edu")
    );

    // something for both: alice's waits for her browser, bob's (no browser) does not
    let proj = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &t.root,
            json!({ "name": "proj" }),
        )
        .await
        .ok()
        .id();
    t.put(
        &format!("/api/v1/groups/{proj}/members"),
        &t.root,
        json!({ "users": ["alice", "bob"] }),
    )
    .await
    .ok();
    let pending = t.app.write(|cx| cx.store.push_pending(cx.now, 3600, 50)).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!((pending[0].0, pending[0].1.kind.as_str()), (alice_id, "member.added"));
    let id = pending[0].1.id;
    t.app.write(move |cx| cx.store.push_sent(id, cx.now)).await.unwrap();
    assert!(t
        .app
        .write(|cx| cx.store.push_pending(cx.now, 3600, 50))
        .await
        .unwrap()
        .is_empty());

    // a push service that forgot the browser drops it; so does turning it off
    t.app
        .write(move |cx| cx.store.push_result(endpoint, false, false, 20))
        .await
        .unwrap();
    assert_eq!(
        t.app
            .read(move |cx| cx.store.push_subscriptions(alice_id))
            .await
            .unwrap()
            .len(),
        1
    );
    t.delete_json("/api/v1/me/push", &bob, json!({ "endpoint": endpoint }))
        .await
        .is(204);
    assert_eq!(
        t.app
            .read(move |cx| cx.store.push_subscriptions(alice_id))
            .await
            .unwrap()
            .len(),
        1,
        "only one's own"
    );
    t.delete_json("/api/v1/me/push", &alice, json!({ "endpoint": endpoint }))
        .await
        .is(204);
    assert!(t
        .app
        .read(move |cx| cx.store.push_subscriptions(alice_id))
        .await
        .unwrap()
        .is_empty());
}

/// A plan may have several servers, and GPUs on any of them: a GPU's server comes with it, and
/// each node gets its part. Taking a server away is done at once; adding one waits (§11.2).
#[tokio::test]
async fn plans_span_servers() {
    use portal_types::access::AccessPlan;
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    t.member(team, "bob").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    let eg = t.everyone(team).await;
    let cpu01 = t.machine_token(team, "cpu01").await;
    let gpu01 = t.machine_token(team, "gpu01").await;
    t.post("/sync/v1/node", &cpu01, json!({ "hostname": "cpu01", "gpus": [] }))
        .await
        .is(204);
    let gpu = |i: u32| json!({ "uuid": format!("GPU-{i}"), "index": i, "model": "A100", "memory_mb": 40960 });
    t.post(
        "/sync/v1/node",
        &gpu01,
        json!({ "hostname": "gpu01", "gpus": [gpu(0), gpu(1)] }),
    )
    .await
    .is(204);
    let nodes = t.get(&format!("/api/v1/teams/{team}/nodes"), &tad).await.ok().body;
    let node = |name: &str| {
        nodes["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["hostname"] == name)
            .unwrap()
            .clone()
    };
    let (cpu, gn) = (node("cpu01")["id"].as_i64().unwrap(), node("gpu01"));
    let (g, g1) = (gn["id"].as_i64().unwrap(), gn["gpus"][1]["id"].as_i64().unwrap());
    // nobody's at first: whoever approves ends what team-everyone holds
    let everyone = t.get(&format!("/api/v1/groups/{eg}/plans"), &tad).await.ok().body;
    for p in everyone.as_array().unwrap() {
        t.post(&format!("/api/v1/plans/{}/end", p["id"]), &tad, json!({}))
            .await
            .is(204);
    }
    let only = |token: &str, host: &str| {
        let (t, token, host) = (&t, token.to_string(), host.to_string());
        async move { t.get("/sync/v1/snapshot", &token).await.ok().body["machines"][host]["only"].clone() }
    };
    assert_eq!(only(&cpu01, "cpu01").await, json!([]));

    // logging in to cpu01, and GPU 1 of gpu01, which brings gpu01 along
    let p = t
        .post(
            &format!("/api/v1/teams/{team}/groups"),
            &alice,
            json!({ "name": "asr" }),
        )
        .await
        .ok()
        .id();
    let asks = format!("/api/v1/groups/{p}/plans");
    let now = unix_now();
    let r = t
        .post(
            &asks,
            &alice,
            json!({ "servers": [cpu], "gpus": [g1], "start_at": now, "end_at": now + 3600, "purpose": "ASR" }),
        )
        .await
        .is(201);
    assert_eq!(r.body["status"], "pending");
    let r = r.id();
    let listed = t.get(&asks, &alice).await.ok().body;
    let mut servers: Vec<String> = listed[0]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["hostname"].as_str().unwrap().to_string())
        .collect();
    servers.sort();
    assert_eq!(servers, ["cpu01", "gpu01"]);
    assert_eq!(
        listed[0]["gpus"],
        json!([{ "id": g1, "node": g, "hostname": "gpu01", "index": 1 }])
    );
    t.post(&format!("/api/v1/plans/{r}/approve"), &tad, json!({}))
        .await
        .is(204);
    assert_eq!(only(&cpu01, "cpu01").await, json!(["alice"]));
    assert_eq!(only(&gpu01, "gpu01").await, json!(["alice"]));
    let at = serde_json::from_value::<AccessPlan>(t.get("/sync/v1/access", &gpu01).await.ok().body)
        .unwrap()
        .gpus_at(now + 60);
    assert_eq!(
        (at["alice"].clone(), at["bob"].is_empty()),
        (vec!["GPU-1".to_string()], true)
    );
    assert!(
        serde_json::from_value::<AccessPlan>(t.get("/sync/v1/access", &cpu01).await.ok().body)
            .unwrap()
            .grants
            .is_empty()
    );

    // taking cpu01 away is done at once
    let plan = format!("/api/v1/plans/{r}");
    let done = t
        .patch(&plan, &alice, json!({ "servers": [g], "gpus": [g1] }))
        .await
        .ok()
        .body;
    assert_eq!((&done["status"], &done["change"]), (&json!("approved"), &Value::Null));
    assert_eq!(only(&cpu01, "cpu01").await, json!([]));
    assert_eq!(only(&gpu01, "gpu01").await, json!(["alice"]));
    // adding it back waits, and the plan goes on as it is meanwhile
    let more = t.patch(&plan, &alice, json!({ "servers": [cpu, g] })).await.ok().body;
    assert_eq!(more["change"]["status"], "pending");
    assert_eq!(only(&cpu01, "cpu01").await, json!([]));
    t.post(
        &format!("/api/v1/plans/{}/approve", more["change"]["id"]),
        &tad,
        json!({}),
    )
    .await
    .is(204);
    assert_eq!(only(&cpu01, "cpu01").await, json!(["alice"]));
    assert_eq!(t.get(&asks, &alice).await.ok().body[0]["gpus"][0]["id"], g1);
}

/// team-everyone is a special group like a user group (§2.4): it comes with the team, it cannot
/// be deleted, its owner is root, and everybody of the team is in it, which nobody changes. A
/// user group has nobody but its user. For volumes and GPUs both are groups like any other.
#[tokio::test]
async fn special_groups() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    t.member(team, "bob").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();

    // made with the team: the first gid, owner root (none of the team), everybody in it
    let all = t.everyone(team).await;
    let group = format!("/api/v1/groups/{all}");
    let g = t.get(&group, &alice).await.ok().body;
    assert_eq!(
        (
            &g["name"],
            &g["kind"],
            &g["gid"],
            &g["owner"],
            &g["members"],
            &g["admins"]
        ),
        (
            &json!("team-everyone"),
            &json!("everyone"),
            &json!(6500),
            &json!(null),
            &json!(["alice", "bob"]),
            &json!([])
        )
    );
    t.member(team, "carol").await;
    assert_eq!(
        t.get(&group, &t.root).await.ok().body["members"],
        json!(["alice", "bob", "carol"])
    );
    // a team needs a gid for it
    t.post(
        &format!("/api/v1/orgs/{org}/teams"),
        &t.root,
        json!({ "name": "vision", "uid_ranges": [[7000, 7999]], "gid_ranges": [] }),
    )
    .await
    .is(422);
    // and nobody names another
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "everyone_group": null }),
    )
    .await
    .is(422);

    // who is in it and who owns it, nobody changes; nor its name, nor that it is there
    for (path, body) in [
        ("members", json!({ "users": ["alice"] })),
        ("admins", json!({ "users": ["alice"] })),
        ("owner", json!({ "user": "alice" })),
    ] {
        t.put(&format!("{group}/{path}"), &t.root, body).await.is(422);
    }
    t.patch(&group, &t.root, json!({ "name": "all" })).await.is(422);
    t.delete(&group, &t.root).await.is(422);
    // the rest is a group's: its gid, what it is called and for, its quota, by an admin
    let g = t
        .patch(
            &group,
            &tad,
            json!({ "gid": 6599, "display_name": "Everybody", "description": "the lab", "quota": 0 }),
        )
        .await
        .ok()
        .body;
    assert_eq!((&g["gid"], &g["display_name"]), (&json!(6599), &json!("Everybody")));
    t.patch(&group, &alice, json!({ "description": "mine" })).await.is(403);

    // the nodes see a group with everybody in it
    let n = t.machine_token(team, "cpu01").await;
    t.post("/sync/v1/node", &n, json!({ "hostname": "cpu01", "gpus": [] }))
        .await
        .is(204);
    let snap = t.get("/sync/v1/snapshot", &n).await.ok().body;
    let line = snap["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["name"] == "team-everyone")
        .unwrap()
        .clone();
    assert_eq!(
        (&line["gid"], &line["kind"], &line["members"]),
        (&json!(6599), &json!("normal"), &json!(["alice", "bob", "carol"]))
    );
    // and it holds a new node: everybody logs in, so the snapshot needs no list
    assert!(snap.get("machines").is_none());
    let asks = format!("{group}/plans");
    assert_eq!(t.get(&asks, &alice).await.ok().body[0]["holder"]["everyone"], true);

    // a volume of it is managed by the team's admins, as a project's is by its managers
    let tree = t.tree(team).await;
    let vol = t
        .volume(
            &format!("/api/v1/storages/{}/volumes", tree.storage),
            &t.root,
            json!({ "name": "Shared", "group": all }),
        )
        .await;
    let vol = format!("/api/v1/volumes/{vol}");
    t.patch(&vol, &alice, json!({ "child_policy": "members" }))
        .await
        .is(403);
    t.patch(&vol, &tad, json!({ "child_policy": "members" })).await.ok();

    // a user group has nobody but its user: nobody added, no admins, whoever asks
    let groups = t.get(&format!("/api/v1/teams/{team}/groups"), &alice).await.ok().body;
    let own = groups
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["kind"] == "user" && g["name"] == "alice")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    for who in [&alice, &t.root] {
        t.put(
            &format!("/api/v1/groups/{own}/members"),
            who,
            json!({ "users": ["alice"] }),
        )
        .await
        .is(422);
        t.put(
            &format!("/api/v1/groups/{own}/admins"),
            who,
            json!({ "users": ["bob"] }),
        )
        .await
        .is(422);
    }
}

/// docker / sudo per machine (§2.8): the users' own attributes are the default machine; a
/// node switched to its own list starts from a copy of it, and the snapshot carries it for
/// that hostname only.
#[tokio::test]
async fn host_groups_per_machine() {
    let t = T::new().await;
    let (org, team) = t.team().await;
    let (alice_id, alice) = t.member(team, "alice").await;
    t.member(team, "bob").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    t.put(
        &format!("/api/v1/teams/{team}/users/{alice_id}/host-groups"),
        &t.root,
        json!({ "host_groups": ["docker"] }),
    )
    .await
    .ok();
    t.everyone(team).await;
    let n1 = t.machine_token(team, "node01").await;
    let n2 = t.machine_token(team, "node02").await;
    for (tok, host) in [(&n1, "node01"), (&n2, "node02")] {
        t.post("/sync/v1/node", tok, json!({ "hostname": host, "gpus": [] }))
            .await
            .is(204);
    }
    let servers = format!("/api/v1/teams/{team}/servers");
    t.get(&servers, &alice).await.is(403);
    let s = t.get(&servers, &tad).await.ok().body;
    assert_eq!(s["default"]["docker"], json!(["alice"]));
    assert_eq!(s["servers"][0]["own_host_groups"], false);
    assert_eq!(s["servers"][0]["docker"], json!(["alice"]));
    let node01 = s["servers"][0]["id"].as_i64().unwrap();
    let node02 = s["servers"][1]["id"].as_i64().unwrap();

    // a node of its own starts as a copy of the default
    t.put(
        &format!("/api/v1/nodes/{node01}/host-groups/sudo"),
        &tad,
        json!({ "users": ["bob"] }),
    )
    .await
    .is(409);
    t.put(
        &format!("/api/v1/nodes/{node01}/host-groups"),
        &tad,
        json!({ "own": true }),
    )
    .await
    .is(204);
    let s = t.get(&servers, &tad).await.ok().body;
    assert_eq!(s["servers"][0]["docker"], json!(["alice"]));
    t.put(
        &format!("/api/v1/nodes/{node01}/host-groups/sudo"),
        &tad,
        json!({ "users": ["bob"] }),
    )
    .await
    .ok();
    t.put(
        &format!("/api/v1/nodes/{node01}/host-groups/docker"),
        &tad,
        json!({ "users": [] }),
    )
    .await
    .ok();
    t.put(
        &format!("/api/v1/nodes/{node01}/host-groups/sudo"),
        &tad,
        json!({ "users": ["nobody"] }),
    )
    .await
    .is(404);
    let snap = t.get("/sync/v1/snapshot", &n1).await.ok().body;
    assert_eq!(
        snap["machines"],
        json!({ "node01": { "host_groups": { "bob": ["sudo"] } } })
    );
    let alice_row = snap["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "alice")
        .unwrap()
        .clone();
    assert_eq!(alice_row["host_groups"], json!(["docker"]));

    // a node of an identity is for that identity's people, team admins included
    let (phd, _) = identities(&t, org).await;
    t.patch(&format!("/api/v1/nodes/{node02}"), &t.root, json!({ "identity": phd }))
        .await
        .ok();
    let s = t.get(&servers, &tad).await.ok().body;
    assert_eq!(s["servers"].as_array().unwrap().len(), 1);
    t.put(
        &format!("/api/v1/nodes/{node02}/host-groups"),
        &tad,
        json!({ "own": true }),
    )
    .await
    .is(404);
    // and only its members log into it: the others are locked there
    let snap = t.get("/sync/v1/snapshot", &n2).await.ok().body;
    assert_eq!(snap["machines"]["node02"]["only"], json!([]));
    t.put(
        &format!("/api/v1/identities/{phd}/members/alice"),
        &t.root,
        json!({ "expires_at": unix_now() + 2 }),
    )
    .await
    .is(204);
    let snap = t.get("/sync/v1/snapshot", &n2).await.ok().body;
    assert_eq!(snap["machines"]["node02"]["only"], json!(["alice"]));
    // when the membership ends, the minute's round moves the serial and she is out again
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let serial = snap["serial"].as_u64().unwrap();
    t.app.write(portal_core::service::IdentityService::tick).await.unwrap();
    let snap = t.get("/sync/v1/snapshot", &n2).await.ok().body;
    assert!(snap["serial"].as_u64().unwrap() > serial);
    assert_eq!(snap["machines"]["node02"]["only"], json!([]));

    // back to the default: its own list goes
    t.put(
        &format!("/api/v1/nodes/{node01}/host-groups"),
        &tad,
        json!({ "own": false }),
    )
    .await
    .is(204);
    let snap = t.get("/sync/v1/snapshot", &n1).await.ok().body;
    assert!(snap["machines"].get("node01").is_none());
}

/// The org's default identity (§2.11): every member of the org holds it, nobody is added to
/// it, and on a node or mount point it is what no identity means.
#[tokio::test]
async fn default_identity_is_everybody() {
    use portal_types::access::AccessPlan;
    let t = T::new().await;
    let (org, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    let tad = t.account("tad").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["tad"] }),
    )
    .await
    .ok();
    let (phd, _) = identities(&t, org).await;
    let lab = t
        .post(
            &format!("/api/v1/orgs/{org}/identities"),
            &t.root,
            json!({ "key": "lab", "name_zh": "Lab 成員", "name_en": "Lab members", "public": true }),
        )
        .await
        .is(201)
        .id();
    let default = format!("/api/v1/orgs/{org}/default-identity");
    t.put(&default, &tad, json!({ "identity": lab })).await.is(403);
    t.put(&default, &t.root, json!({ "identity": lab })).await.ok();

    // everybody in the org holds it, without being added
    assert!(t.get("/api/v1/me", &alice).await.ok().body["identities"]
        .as_array()
        .unwrap()
        .contains(&json!(lab)));
    let list = t.get(&format!("/api/v1/orgs/{org}/identities"), &alice).await.ok().body;
    assert_eq!(list["default"], lab);
    let row = list["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["key"] == "lab")
        .unwrap()
        .clone();
    assert_eq!(
        (row["member"].clone(), row["default"].clone()),
        (json!(true), json!(true))
    );
    let mine = t.get("/api/v1/me/identities", &alice).await.ok().body;
    assert_eq!(keys(&mine["held"], "key"), ["lab"]);
    assert!(mine["open"].as_array().unwrap().iter().all(|i| i["key"] != "lab"));
    t.put(&format!("/api/v1/identities/{lab}/members/alice"), &t.root, json!({}))
        .await
        .is(409);
    t.post(&format!("/api/v1/identities/{lab}/requests"), &alice, json!({}))
        .await
        .is(409);
    t.patch(
        &format!("/api/v1/teams/{team}"),
        &t.root,
        json!({ "registration_mode": "approval" }),
    )
    .await
    .ok();
    let form = t.get(&format!("/api/v1/register/{team}"), "").await.ok().body;
    assert_eq!(keys(&form["identities"], "key"), ["ms"]);

    // on a node it is no identity; one GPU of a PhD node can still be opened to everybody
    t.everyone(team).await;
    let node01 = t.machine_token(team, "node01").await;
    let gpu = |i: u32| json!({ "uuid": format!("GPU-{i}"), "index": i });
    t.post(
        "/sync/v1/node",
        &node01,
        json!({ "hostname": "node01", "gpus": [gpu(0), gpu(1)] }),
    )
    .await
    .is(204);
    let nodes = t.get(&format!("/api/v1/teams/{team}/nodes"), &t.root).await.ok().body;
    assert_eq!(nodes["default_identity"]["key"], "lab");
    let node = nodes["nodes"][0]["id"].as_i64().unwrap();
    let g1 = nodes["nodes"][0]["gpus"][1]["id"].as_i64().unwrap();
    let n = t
        .patch(&format!("/api/v1/nodes/{node}"), &t.root, json!({ "identity": lab }))
        .await
        .ok()
        .body;
    assert_eq!(n["identity"], Value::Null);
    t.patch(&format!("/api/v1/nodes/{node}"), &t.root, json!({ "identity": phd }))
        .await
        .ok();
    t.patch(&format!("/api/v1/gpus/{g1}"), &t.root, json!({ "identity": lab }))
        .await
        .is(204);
    let seen = t.get(&format!("/api/v1/teams/{team}/nodes"), &alice).await.ok().body;
    assert_eq!(seen["nodes"][0]["gpus"].as_array().unwrap().len(), 1);
    let plan: AccessPlan = serde_json::from_value(t.get("/sync/v1/access", &node01).await.ok().body).unwrap();
    assert_eq!(plan.gpus_at(unix_now())["alice"], ["GPU-1"]);
    // and nobody is locked out of a node of the default identity
    t.patch(&format!("/api/v1/nodes/{node}"), &t.root, json!({ "identity": null }))
        .await
        .ok();
    let snap = t.get("/sync/v1/snapshot", &node01).await.ok().body;
    assert!(snap.get("machines").is_none());
}

/// A passkey as a phone or a laptop keeps one: an ES256 key and a counter, answering the way
/// WebAuthn authenticators do (CBOR, authenticator data, a signature over it and the client
/// data).
struct Authenticator {
    rng: ring::rand::SystemRandom,
    pair: ring::signature::EcdsaKeyPair,
    id: Vec<u8>,
    count: u32,
}

impl Authenticator {
    fn new(count: u32) -> Self {
        use ring::signature::{EcdsaKeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        let id = (0..16).map(|i| i as u8 * 7 + count as u8).collect();
        Authenticator { rng, pair, id, count }
    }

    fn head(major: u8, n: usize) -> Vec<u8> {
        match n {
            0..=23 => vec![major << 5 | n as u8],
            24..=255 => vec![major << 5 | 24, n as u8],
            _ => vec![major << 5 | 25, (n >> 8) as u8, n as u8],
        }
    }

    /// {1: 2, 3: -7, -1: 1, -2: x, -3: y}
    fn cose(&self) -> Vec<u8> {
        use ring::signature::KeyPair;
        let p = self.pair.public_key().as_ref();
        let mut k = vec![0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21];
        k.extend(Self::head(2, 32));
        k.extend(&p[1..33]);
        k.push(0x22);
        k.extend(Self::head(2, 32));
        k.extend(&p[33..]);
        k
    }

    fn auth_data(&self, rp_id: &str, flags: u8, credential: bool) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        let mut b = Sha256::digest(rp_id.as_bytes()).to_vec();
        b.push(flags | if credential { 0x40 } else { 0 });
        b.extend(self.count.to_be_bytes());
        if credential {
            b.extend([0u8; 16]);
            b.extend((self.id.len() as u16).to_be_bytes());
            b.extend(&self.id);
            b.extend(self.cose());
        }
        b
    }

    fn client_data(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
        json!({ "type": kind, "challenge": challenge, "origin": origin, "crossOrigin": false })
            .to_string()
            .into_bytes()
    }

    /// navigator.credentials.create: flags 0x05 = user present and verified.
    fn make(&self, rp_id: &str, origin: &str, challenge: &str) -> Value {
        use portal_core::webauthn::b64url;
        let auth = self.auth_data(rp_id, 0x05, true);
        // {"fmt": "none", "attStmt": {}, "authData": h'…'}
        let mut att = vec![0xa3, 0x63];
        att.extend(b"fmt");
        att.push(0x64);
        att.extend(b"none");
        att.push(0x67);
        att.extend(b"attStmt");
        att.push(0xa0);
        att.push(0x68);
        att.extend(b"authData");
        att.extend(Self::head(2, auth.len()));
        att.extend(&auth);
        json!({ "client_data_json": b64url(&Self::client_data("webauthn.create", challenge, origin)),
                "attestation_object": b64url(&att), "transports": ["internal", "hybrid"], "name": "  my   laptop " })
    }

    /// navigator.credentials.get, the counter moving on.
    fn sign(&mut self, rp_id: &str, origin: &str, challenge: &str, flags: u8, handle: &str) -> Value {
        use portal_core::webauthn::b64url;
        use sha2::{Digest, Sha256};
        self.count += 1;
        let auth = self.auth_data(rp_id, flags, false);
        let cd = Self::client_data("webauthn.get", challenge, origin);
        let mut msg = auth.clone();
        msg.extend(Sha256::digest(&cd));
        let sig = self.pair.sign(&self.rng, &msg).unwrap();
        json!({ "id": b64url(&self.id), "client_data_json": b64url(&cd), "authenticator_data": b64url(&auth),
                "signature": b64url(sig.as_ref()), "user_handle": handle })
    }
}

/// Passkeys (DESIGN §8): made by a signed-in account that gives its password again, for the
/// portal's own addresses only; signing in with one is a session like a password's, used once
/// per challenge, verified user, the counter going forward. A reset by the system admin may
/// take them away.
#[tokio::test]
async fn passkeys() {
    use portal_core::webauthn::Site;
    // without origins set there are none
    let plain = T::new().await;
    plain.post("/api/v1/auth/passkey/options", "", json!({})).await.is(404);

    let origins = [
        "https://portal.example.edu".to_string(),
        "https://portal-in.example.edu".to_string(),
    ];
    let settings = Settings {
        secure_cookies: true,
        trust_proxy: false,
        trusted: None,
        public_url: None,
        passkeys: Some(Site::new(&origins, None).unwrap()),
    };
    let t = T::with_settings(Db::memory(), settings).await;
    let rp = "example.edu";
    let (inside, outside, evil) = (
        "https://portal-in.example.edu",
        "https://portal.example.edu",
        "https://evil.example.edu",
    );
    let alice = t.account("alice").await;
    let bob = t.account("bob").await;
    let list = t.get("/api/v1/me/passkeys", &alice).await.ok().body;
    assert_eq!(
        (&list["enabled"], &list["rp_id"], &list["passkeys"]),
        (&json!(true), &json!(rp), &json!([]))
    );

    // making one takes the password again
    let options = "/api/v1/me/passkeys/options";
    t.post(options, &alice, json!({ "password": "wrong" })).await.is(422);
    let o = t
        .post(options, &alice, json!({ "password": "alice-password" }))
        .await
        .ok()
        .body;
    assert_eq!(
        (&o["rp"]["id"], &o["user"]["name"], &o["algorithms"]),
        (&json!(rp), &json!("alice"), &json!([-7, -8, -257]))
    );
    let mut key = Authenticator::new(0);
    let made = key.make(rp, inside, o["challenge"].as_str().unwrap());
    // not for somebody else, and not at another site under the same domain
    t.post("/api/v1/me/passkeys", &bob, made.clone()).await.is(422);
    let o = t
        .post(options, &alice, json!({ "password": "alice-password" }))
        .await
        .ok()
        .body;
    let wrong = key.make(rp, evil, o["challenge"].as_str().unwrap());
    t.post("/api/v1/me/passkeys", &alice, wrong).await.is(422);
    let o = t
        .post(options, &alice, json!({ "password": "alice-password" }))
        .await
        .ok()
        .body;
    let p = t
        .post(
            "/api/v1/me/passkeys",
            &alice,
            key.make(rp, inside, o["challenge"].as_str().unwrap()),
        )
        .await
        .is(201)
        .body;
    assert_eq!(
        (&p["name"], &p["alg"], &p["synced"]),
        (&json!("my laptop"), &json!(-7), &json!(false))
    );
    // its challenge is used up, and the same passkey again is refused
    t.post(
        "/api/v1/me/passkeys",
        &alice,
        key.make(rp, inside, o["challenge"].as_str().unwrap()),
    )
    .await
    .is(422);
    let o = t
        .post(options, &alice, json!({ "password": "alice-password" }))
        .await
        .ok()
        .body;
    assert_eq!(o["exclude"].as_array().unwrap().len(), 1);
    t.post(
        "/api/v1/me/passkeys",
        &alice,
        key.make(rp, inside, o["challenge"].as_str().unwrap()),
    )
    .await
    .is(409);
    let handle = o["user"]["id"].as_str().unwrap().to_string();

    // signing in, at either address
    let challenge = || async {
        let c = t.post("/api/v1/auth/passkey/options", "", json!({})).await.ok().body;
        assert_eq!(c["rp_id"], rp);
        c["challenge"].as_str().unwrap().to_string()
    };
    let c = challenge().await;
    let signed = key.sign(rp, outside, &c, 0x05, &handle);
    let r = t.post("/api/v1/auth/passkey/login", "", signed.clone()).await.ok();
    assert!(r.headers[SET_COOKIE].to_str().unwrap().starts_with("portal_session="));
    let token = r.body["token"].as_str().unwrap().to_string();
    assert_eq!(t.get("/api/v1/me", &token).await.ok().body["account"]["login"], "alice");
    // a challenge signs in once
    t.post("/api/v1/auth/passkey/login", "", signed).await.is(401);
    // not from another site, not without the user verified, not with another signature,
    // not with somebody else's handle, not with the counter gone back
    let c = challenge().await;
    t.post("/api/v1/auth/passkey/login", "", key.sign(rp, evil, &c, 0x05, &handle))
        .await
        .is(401);
    let c = challenge().await;
    t.post(
        "/api/v1/auth/passkey/login",
        "",
        key.sign(rp, inside, &c, 0x01, &handle),
    )
    .await
    .is(401);
    let c = challenge().await;
    let mut forged = key.sign(rp, inside, &c, 0x05, &handle);
    let other = Authenticator::new(9).sign(rp, inside, &c, 0x05, &handle);
    forged["signature"] = other["signature"].clone();
    t.post("/api/v1/auth/passkey/login", "", forged).await.is(401);
    let c = challenge().await;
    t.post("/api/v1/auth/passkey/login", "", key.sign(rp, inside, &c, 0x05, "AAAA"))
        .await
        .is(401);
    let c = challenge().await;
    key.count = 0;
    t.post(
        "/api/v1/auth/passkey/login",
        "",
        key.sign(rp, inside, &c, 0x05, &handle),
    )
    .await
    .is(401);
    key.count = 10;
    let c = challenge().await;
    t.post("/api/v1/auth/passkey/login", "", key.sign(rp, inside, &c, 0x05, ""))
        .await
        .ok();
    let listed = t.get("/api/v1/me/passkeys", &alice).await.ok().body;
    assert!(listed["passkeys"][0]["last_used_at"].is_i64());

    // the account's own to rename and remove
    let id = p["id"].as_i64().unwrap();
    let one = format!("/api/v1/me/passkeys/{id}");
    t.patch(&one, &bob, json!({ "name": "mine" })).await.is(404);
    t.delete(&one, &bob).await.is(404);
    t.patch(&one, &alice, json!({ "name": "phone" })).await.is(204);
    assert_eq!(
        t.get("/api/v1/me/passkeys", &alice).await.ok().body["passkeys"][0]["name"],
        "phone"
    );

    // a reset by the system admin may take them away
    let account = t.get("/api/v1/me", &alice).await.ok().body["account"]["id"]
        .as_i64()
        .unwrap();
    t.put(
        &format!("/api/v1/accounts/{account}/password"),
        &t.root,
        json!({ "password": "a-new-password", "revoke_passkeys": true }),
    )
    .await
    .is(204);
    let c = challenge().await;
    t.post(
        "/api/v1/auth/passkey/login",
        "",
        key.sign(rp, inside, &c, 0x05, &handle),
    )
    .await
    .is(401);
}

#[tokio::test]
async fn closed_volumes_are_not_looked_into() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice_s) = t.member(team, "alice").await;
    let (_, carol_s) = t.member(team, "carol").await;
    let ta = t.account("ta").await;
    t.put(
        &format!("/api/v1/teams/{team}/admins"),
        &t.root,
        json!({ "accounts": ["ta"] }),
    )
    .await
    .ok();
    let storage = t
        .post(
            &format!("/api/v1/teams/{team}/storages"),
            &t.root,
            json!({ "name": "nas07", "nfs_host": "10.0.0.7", "nfs_path": "/mnt/Storage" }),
        )
        .await
        .is(201)
        .id();
    let groups = format!("/api/v1/teams/{team}/groups");
    let secret = t
        .post(
            &groups,
            &alice_s,
            json!({ "name": "secret", "display_name": "Hush", "visibility": "private" }),
        )
        .await
        .ok()
        .id();
    let open = t.post(&groups, &t.root, json!({ "name": "open" })).await.ok().id();
    let root = format!("/api/v1/storages/{storage}/volumes");
    let sec = t
        .volume(&root, &t.root, json!({ "name": "Secret", "group": secret }))
        .await;
    let _pub = t.volume(&root, &t.root, json!({ "name": "Pub", "group": open })).await;
    let inner = t
        .volume(
            &format!("/api/v1/volumes/{sec}/children"),
            &alice_s,
            json!({ "name": "inner", "group": secret }),
        )
        .await;
    let row = |body: &Value, name: &str| -> Value {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .cloned()
            .unwrap()
    };

    // somebody else in the team: the name, not what is in or below it, like on the NAS
    let top = t.get(&root, &carol_s).await.ok().body;
    assert_eq!(names(&top["items"], "name"), ["Pub", "Secret"]);
    assert_eq!(
        (
            row(&top, "Secret")["enters"].clone(),
            row(&top, "Secret")["child_count"].clone()
        ),
        (json!(false), json!(0))
    );
    assert_eq!(row(&top, "Pub")["enters"], true);
    let found = t.get(&format!("{root}?q=inner"), &carol_s).await.ok().body;
    assert_eq!(found["total"], 0);
    // nor which project it is, when the project is private (DESIGN §2.9), not even by searching
    let s = row(&top, "Secret");
    assert_eq!(
        (&s["group_hidden"], &s["group"], &s["group_label"], &s["group_id"]),
        (&json!(true), &Value::Null, &Value::Null, &Value::Null)
    );
    let p = row(&top, "Pub");
    assert_eq!((&p["group_hidden"], &p["group_label"]), (&json!(false), &json!("open")));
    assert_eq!(t.get(&format!("{root}?q=hush"), &carol_s).await.ok().body["total"], 0);
    assert_eq!(t.get(&format!("{root}?q=open"), &carol_s).await.ok().body["total"], 1);
    t.get(&format!("/api/v1/volumes/{sec}"), &carol_s).await.is(403);
    t.get(&format!("{root}?parent={sec}"), &carol_s).await.is(403);
    t.get(&format!("/api/v1/volumes/{sec}/jobs"), &carol_s).await.is(403);
    t.put(&format!("/api/v1/volumes/{sec}/pin"), &carol_s, json!({}))
        .await
        .is(403);
    t.get(&format!("/api/v1/volumes/{inner}"), &carol_s).await.is(404);

    // its project's people and the team admins: everything
    for who in [&alice_s, &ta] {
        let top = t.get(&root, who).await.ok().body;
        assert_eq!(
            (
                row(&top, "Secret")["enters"].clone(),
                row(&top, "Secret")["child_count"].clone()
            ),
            (json!(true), json!(1))
        );
        assert_eq!(t.get(&format!("{root}?q=inner"), who).await.ok().body["total"], 1);
        assert_eq!(t.get(&format!("{root}?q=hush"), who).await.ok().body["total"], 2);
        assert_eq!(row(&top, "Secret")["group_label"], "Hush");
        t.get(&format!("/api/v1/volumes/{inner}"), who).await.ok();
        t.get(&format!("{root}?parent={sec}"), who).await.ok();
    }
}

#[tokio::test]
async fn disabling_an_account() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (dora_user, dora_s) = t.member(team, "dora").await;
    t.member(team, "eve").await;
    let machine = t.machine_token(team, "node01").await;
    let accounts = t.get("/api/v1/accounts", &t.root).await.ok().body;
    let id_of = |login: &str| -> i64 {
        accounts
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["login"] == login)
            .unwrap()["id"]
            .as_i64()
            .unwrap()
    };
    let (dora, root) = (
        format!("/api/v1/accounts/{}", id_of("dora")),
        format!("/api/v1/accounts/{}", id_of("root")),
    );
    let user = format!("/api/v1/teams/{team}/users/{dora_user}");
    let locked = |s: &Snapshot, name: &str| s.users.iter().find(|u| u.username == name).unwrap().locked;
    let before = t.snapshot(&machine).await;
    assert!(!locked(&before, "dora"));

    // the system admin's, and never one's own
    t.patch(&dora, &dora_s, json!({ "disabled": true })).await.is(403);
    t.patch(&root, &t.root, json!({ "disabled": true })).await.is(422);

    // disabled: signed out, no signing in again, its users locked on the machines at once
    let r = t.patch(&dora, &t.root, json!({ "disabled": true })).await.ok();
    assert!(r.body["disabled_at"].is_i64());
    t.get("/api/v1/me", &dora_s).await.is(401);
    let sign_in = |pw: &str| json!({ "login": "dora", "password": pw });
    t.post("/api/v1/auth/login", "", sign_in("wrong-password"))
        .await
        .is(401);
    let r = t.post("/api/v1/auth/login", "", sign_in("dora-password")).await.is(409);
    assert_eq!(r.body["error"], "conflict: this account is disabled");
    let after = t.snapshot(&machine).await;
    assert!(after.serial > before.serial);
    assert!(locked(&after, "dora"));
    assert!(!locked(&after, "eve"));
    // the user's own setting is not touched
    let u = t.get(&user, &t.root).await.ok().body;
    assert_eq!(
        (u["locked"].clone(), u["account_disabled"].clone()),
        (json!(false), json!(true))
    );
    let audit = t.get("/api/v1/audit", &t.root).await.ok().body;
    assert!(audit.to_string().contains("account.disable"));

    // enabled again: each user as its own setting says
    t.patch(&user, &t.root, json!({ "locked": true })).await.ok();
    let r = t.patch(&dora, &t.root, json!({ "disabled": false })).await.ok();
    assert_eq!(r.body["disabled_at"], Value::Null);
    t.login("dora", "dora-password").await;
    assert!(locked(&t.snapshot(&machine).await, "dora"), "locked by itself still");
    t.patch(&user, &t.root, json!({ "locked": false })).await.ok();
    assert!(!locked(&t.snapshot(&machine).await, "dora"));

    // a system admin in use is always left: a disabled one does not count, nor hold up
    t.post(
        "/api/v1/accounts",
        &t.root,
        json!({ "login": "boss", "password": "boss-password", "is_system_admin": true }),
    )
    .await
    .is(201);
    let boss = format!(
        "/api/v1/accounts/{}",
        t.get("/api/v1/accounts", &t.root)
            .await
            .ok()
            .body
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["login"] == "boss")
            .unwrap()["id"]
    );
    t.patch(&boss, &t.root, json!({ "disabled": true })).await.ok();
    t.patch(&root, &t.root, json!({ "is_system_admin": false }))
        .await
        .is(409);
    t.delete(&boss, &t.root).await.is(204);
}

/// A new project is private unless its maker picks otherwise (v0.42, DESIGN §10.2): made by an
/// admin, asked for as a draft, or made along with a volume. A subgroup takes the visibility of
/// the group above; team-everyone stays public_read.
#[tokio::test]
async fn new_projects_are_private() {
    let t = T::new().await;
    let (_, team) = t.team().await;
    let (_, alice) = t.member(team, "alice").await;
    let tree = t.tree(team).await;
    let groups = format!("/api/v1/teams/{team}/groups");

    let made = t.post_as_is(&groups, &t.root, json!({ "name": "quiet" })).await.is(201);
    assert_eq!(made.body["visibility"], "private");
    let asked = t
        .post_as_is(
            &format!("/api/v1/teams/{team}/drafts"),
            &alice,
            json!({ "name": "asked" }),
        )
        .await
        .is(201);
    assert_eq!(asked.body["visibility"], "private");
    t.post_as_is(
        &tree.code,
        &alice,
        json!({ "name": "Mine", "new_group": { "name": "mine" } }),
    )
    .await
    .is(201);
    let open = t
        .post_as_is(&groups, &t.root, json!({ "name": "open", "visibility": "public_read" }))
        .await
        .is(201)
        .id();
    let sub = t
        .post_as_is(&groups, &t.root, json!({ "name": "open-sub", "parent": open }))
        .await
        .is(201);
    assert_eq!(sub.body["visibility"], "public_read");

    let all = t.get(&groups, &t.root).await.ok().body;
    let vis = |name: &str| {
        all.as_array()
            .unwrap()
            .iter()
            .find(|g| g["name"] == name)
            .map(|g| g["visibility"].clone())
    };
    assert_eq!(vis("mine"), Some(json!("private")));
    assert_eq!(vis("team-everyone"), Some(json!("public_read")));
}
