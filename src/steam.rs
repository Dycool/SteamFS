use anyhow::{Context, Result, bail, ensure};
use futures::{StreamExt, stream};
use std::{
    collections::HashSet,
    fs,
    io::{IsTerminal, Write},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};
use steamwire::{
    Config, EMsg, EResult, Error, SteamClient,
    cdn::{CdnClient, ChunkData, DepotManifest, Server},
    handlers::{apps::PicsRequest, auth::AuthSessionDetails, user::LogOnDetails},
    protos::steam::{CPlayerGetOwnedGamesRequest, CPlayerGetOwnedGamesResponse},
    types::kv::KeyValue,
};
use stellar_agent_windows_identity::{dpapi_protect, dpapi_unprotect};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

pub fn home() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Missing LOCALAPPDATA")?)
            .join("SteamFS"),
    )
}
pub mod account;
fn qr(url: &str) {
    if let Ok(code) = qrcode::QrCode::new(url) {
        println!(
            "{}",
            code.render::<qrcode::render::unicode::Dense1x2>().build()
        );
    }
}

pub struct Content {
    pub depots: Vec<(Arc<Depot>, DepotManifest)>,
    pub executables: Vec<String>,
    pub restricted: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    Saved,
    Once,
    Remember,
}

fn credentials(path: &std::path::Path) -> Result<(String, Zeroizing<String>)> {
    let bytes = Zeroizing::new(dpapi_unprotect(&fs::read(path)?)?);
    let mut data: serde_json::Value = serde_json::from_slice(&bytes)?;
    let mut take = |key: &str| match data[key].take() {
        serde_json::Value::String(value) if !value.is_empty() => Ok(value),
        _ => bail!("Invalid saved login"),
    };
    Ok((take("Account")?, Zeroizing::new(take("Token")?)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    SignedOut,
    Offline,
}
impl SessionEnd {
    fn from_result(code: EResult) -> Self {
        match code {
            EResult::Invalid
            | EResult::Fail
            | EResult::NoConnection
            | EResult::Timeout
            | EResult::Busy
            | EResult::ConnectFailed
            | EResult::RemoteDisconnect
            | EResult::RateLimitExceeded
            | EResult::AccountLoginDeniedThrottle
            | EResult::TryAnotherCM
            | EResult::ServiceUnavailable => Self::Offline,
            _ => Self::SignedOut,
        }
    }
    fn from_event(event: steamwire::Event) -> Option<Self> {
        use steamwire::{Event, protos::steam::CMsgClientLoggedOff};
        match event {
            Event::Message(p) if p.emsg == EMsg::ClientLoggedOff => {
                let code = p
                    .decode::<CMsgClientLoggedOff>()
                    .map_or(EResult::Invalid, |m| EResult(m.eresult()));
                Some(Self::from_result(code))
            }
            Event::Disconnected { .. } => Some(Self::Offline),
            _ => None,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::SignedOut => "Steam ended this session. Sign in again to continue.",
            Self::Offline => "Lost the Steam connection. Check your network and mount again.",
        }
    }
}
pub type Status = tokio::sync::watch::Receiver<Option<SessionEnd>>;

// A logoff often arrives just before a socket disconnect. Preserve the first reason.
type Packages = tokio::sync::watch::Receiver<Option<Vec<PicsRequest>>>;
async fn monitor(
    packages: tokio::sync::watch::Sender<Option<Vec<PicsRequest>>>,
    mut events: steamwire::Events,
    signal: tokio::sync::watch::Sender<Option<SessionEnd>>,
) {
    while let Some(event) = events.recv().await {
        if let steamwire::Event::Message(p) = &event
            && p.emsg == EMsg::ClientLicenseList
            && let Ok(list) = p.decode::<steamwire::protos::steam::CMsgClientLicenseList>()
        {
            packages.send_replace(Some(
                list.licenses
                    .iter()
                    .filter(|l| l.package_id() != 0)
                    .map(|l| PicsRequest {
                        id: l.package_id(),
                        access_token: l.access_token(),
                    })
                    .collect(),
            ));
        }
        if let Some(reason) = SessionEnd::from_event(event) {
            signal.send_replace(Some(reason));
            return;
        }
    }
    signal.send_replace(Some(SessionEnd::Offline));
}

pub(crate) async fn while_signed_in<T>(
    status: &Status,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let mut watch = status.clone();
    if let Some(reason) = *watch.borrow() {
        bail!(reason.message())
    }
    tokio::select! {
        biased;
        _ = watch.changed() => bail!(watch.borrow().unwrap_or(SessionEnd::Offline).message()),
        result=operation=>result
    }
}

#[derive(Clone, Copy)]
struct Job {
    source: Option<u32>,
    optional: u32,
    id: u32,
    gid: u64,
    selected: bool,
    dlc: u32,
    eligible: bool,
    default_selected: bool,
    size: u64,
}
pub struct InstallRecord {
    pub disabled: Vec<u32>,
    pub optional: Vec<u32>,
    pub owners: std::collections::BTreeMap<u32, u32>,
    pub language: String,
    pub build: u64,
    pub dir: String,
    pub depots: Vec<(u32, u64, u64)>,
}
#[derive(Clone)]
struct Plan {
    disabled: Vec<u32>,
    optional: Vec<u32>,
    language: String,
    music: bool,
    tool: bool,
    build: u64,
    install: String,
    jobs: Vec<Job>,
    executables: Vec<String>,
}
impl Plan {
    fn include_dlc(&mut self, id: u32, dlc: &KeyValue, owned: &HashSet<u32>) {
        if !owned.contains(&id)
            || !dlc["common"]["type"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case("dlc"))
        {
            return;
        }
        for mut job in Self::parse(dlc, owned).jobs {
            if (job.dlc != 0 && job.dlc != id) || self.jobs.iter().any(|j| j.id == job.id) {
                continue;
            }
            job.dlc = id;
            job.source = Some(id);
            self.jobs.push(job);
        }
    }
    fn same_release(&self, latest: &Self) -> bool {
        self.build == latest.build
            && self.install == latest.install
            && self.jobs.iter().filter(|j| j.selected).all(|j| {
                latest
                    .jobs
                    .iter()
                    .any(|new| new.id == j.id && new.gid == j.gid)
            })
    }
    fn configure(&mut self, kv: &KeyValue) {
        self.optional = dlc_list(kv, "OptionalDLC");
        self.set_disabled(disabled_dlc(kv));
    }
    fn set_disabled(&mut self, ids: Vec<u32>) {
        self.disabled = ids;
        for job in &mut self.jobs {
            if job.dlc != 0 {
                job.selected = job.default_selected
                    && (job.optional == 0 || self.optional.contains(&job.optional))
                    && !self.disabled.contains(&job.dlc);
            }
        }
    }
    fn parse(appinfo: &KeyValue, owned: &HashSet<u32>) -> Self {
        let depots = &appinfo["depots"];
        let executables = appinfo["config"]["launch"]
            .children()
            .iter()
            .filter(|item| {
                item["config"]["oslist"].as_str().is_none_or(|os| {
                    os.is_empty()
                        || os
                            .split(',')
                            .any(|v| v.trim().eq_ignore_ascii_case("windows"))
                })
            })
            .filter_map(|item| {
                item["executable"]
                    .as_str()
                    .map(|name| name.replace('/', "\\"))
            })
            .collect();
        let mut jobs = Vec::new();
        for entry in depots.children() {
            let Ok(id) = entry.name.parse::<u32>() else {
                continue;
            };
            if let Some(gid) = entry["manifests"]["public"]["gid"]
                .as_u64()
                .filter(|g| *g != 0)
            {
                let dlc = entry["dlcappid"].as_u32().unwrap_or_default();
                let eligible = dlc == 0 || owned.contains(&dlc);
                jobs.push(Job {
                    source: None,
                    optional: entry["config"]["optionaldlc"].as_u32().unwrap_or_default(),
                    id,
                    gid,
                    selected: eligible
                        && compatible(entry)
                        && entry["config"]["optionaldlc"].as_u32().unwrap_or_default() == 0,
                    default_selected: eligible && compatible(entry),
                    dlc,
                    eligible,
                    size: entry["manifests"]["public"]["size"]
                        .as_u64()
                        .unwrap_or_default(),
                })
            }
        }

        let install = appinfo["config"]["installdir"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        Self {
            disabled: Vec::new(),
            optional: Vec::new(),
            language: "english".to_owned(),
            tool: appinfo["common"]["type"]
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case("tool")),
            music: appinfo["common"]["type"]
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case("music")),
            build: depots["branches"]["public"]["buildid"]
                .as_u64()
                .unwrap_or_default(),
            install,
            jobs,
            executables,
        }
    }
}
pub struct Access {
    depots: Vec<(Arc<Depot>, u64)>,
    restricted: usize,
    executables: Vec<String>,
}
impl Access {
    pub fn version(&self) -> Vec<(u32, u64)> {
        self.depots.iter().map(|(d, gid)| (d.id, *gid)).collect()
    }
    pub async fn download(self) -> Result<Content> {
        let mut loads = stream::iter(self.depots)
            .map(|(depot, gid)| async move {
                let code = depot
                    .client
                    .get_manifest_request_code(depot.id, depot.app, gid, None, None)
                    .await?;
                ensure!(code != 0, "Manifest access denied");
                let manifest = depot.manifest(gid, code).await?;
                println!(
                    "App {} depot {} manifest {gid}, {} entries",
                    depot.app,
                    depot.id,
                    manifest.files.len()
                );
                Ok::<_, anyhow::Error>((depot, manifest))
            })
            .buffered(4);
        let mut depots = Vec::new();
        while let Some(item) = loads.next().await {
            depots.push(item?)
        }
        Ok(Content {
            depots,
            restricted: self.restricted,
            executables: self.executables,
        })
    }
}
pub struct Session {
    // Owned, unlisted DLC can still advertise its parent in product info.
    children: parking_lot::RwLock<std::collections::BTreeMap<u32, HashSet<u32>>>,
    grants: tokio::sync::OnceCell<HashSet<u32>>,
    packages: Packages,
    plans: parking_lot::RwLock<std::collections::HashMap<u32, Arc<Plan>>>,
    servers: tokio::sync::OnceCell<Vec<Server>>,
    cdn: CdnClient,
    pub status: Status,
    client: SteamClient,
    pub profile: String,
}
impl Session {
    pub fn connected(&self) -> bool {
        self.status.borrow().is_none() && self.client.is_logged_on() && self.client.is_connected()
    }

    pub async fn connect(method: SignIn, events: Option<&crate::gui::Reporter>) -> Result<Self> {
        // reqwest's provider-free rustls configuration needs a process provider.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let profile = account::current();
        let path = profile.session()?;
        let renew = || {
            if let Some(tx) = events {
                let _ = tx.send(crate::gui::Event::Renew);
            }
        };
        let remembered = if method == SignIn::Saved {
            Some(credentials(&path).inspect_err(|_| renew()).context(
                "A saved SteamFS login is required. Sign in again or run SteamFS.exe login.",
            )?)
        } else {
            None
        };
        let remember = method == SignIn::Remember;
        let (client, callbacks) = SteamClient::connect(Config::default()).await?;
        let (signal, status) = tokio::sync::watch::channel(None);
        let (tx, packages) = tokio::sync::watch::channel(None);
        tokio::spawn(monitor(tx, callbacks, signal));
        let (username, token) = if let Some(auth) = remembered {
            auth
        } else {
            ensure!(
                events.is_some() || std::io::stdout().is_terminal(),
                "QR login requires a private terminal"
            );
            let mut session = client
                .begin_auth_session_via_qr(&AuthSessionDetails {
                    device_friendly_name: "SteamFS".into(),
                    persistent: remember,
                    ..Default::default()
                })
                .await?;
            let show = |url: &str| {
                if let Some(tx) = events {
                    if let Ok(code) = qrcode::QrCode::new(url) {
                        let _ = tx.send(crate::gui::Event::Code(code));
                    }
                } else {
                    qr(url)
                }
            };
            show(session.challenge_url());
            let tokens = session.wait(show).await?;
            (tokens.account_name, Zeroizing::new(tokens.refresh_token))
        };
        let logon = client
            .log_on(LogOnDetails {
                username: username.clone(),
                access_token: Some(token.to_string()),
                login_id: Some(std::process::id()),
                should_remember_password: method != SignIn::Once,
                ..Default::default()
            })
            .await
            .map_err(|e| {
                if method == SignIn::Saved && matches!(e, Error::Steam(code) if SessionEnd::from_result(code)==SessionEnd::SignedOut) {
                    renew();
                    anyhow::Error::from(e)
                        .context("Steam rejected the saved login. Sign in again to mount.")
                } else {
                    anyhow::Error::from(e)
                        .context("Steam sign-in failed. Check your connection and try again.")
                }
            })?;
        let id = logon.steam_id.as_u64();
        ensure!(id != 0, "Steam did not return an account");
        if method != SignIn::Once {
            ensure!(
                profile.id.is_none_or(|expected| expected == id)
                    && account::current().id.is_none_or(|active| active == id),
                "Steam account mismatch. Switch to the matching account and retry."
            );
        }
        let root = home()?;
        let destination = account::path(&root, id);
        if remember || (method == SignIn::Saved && path != destination) {
            let plain = Zeroizing::new(serde_json::to_vec(&std::collections::BTreeMap::from([
                ("Account", username.as_str()),
                ("Token", token.as_str()),
            ]))?);
            fs::create_dir_all(root.join("accounts"))?;
            let mut tmp = tempfile::NamedTempFile::new_in(home()?)?;
            tmp.write_all(&dpapi_protect(&plain)?)?;
            tmp.as_file().sync_all()?;
            tmp.persist(&destination)?;
            if path == root.join("session.bin") && path.is_file() {
                fs::remove_file(&path)?;
            }
        }
        if method != SignIn::Once {
            let _ = fs::write(root.join("last-account"), id.to_string());
        }
        let http = reqwest::Client::builder()
            .tls_backend_rustls()
            .http1_only()
            .tcp_nodelay(true)
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let cdn = CdnClient::with_http_client(http);
        Ok(Self {
            packages,
            children: Default::default(),
            grants: Default::default(),
            plans: Default::default(),
            servers: Default::default(),
            cdn,
            client,
            profile: id.to_string(),
            status,
        })
    }

    async fn grants(&self) -> Result<&HashSet<u32>> {
        self.grants
            .get_or_try_init(|| async {
                let mut rx = self.packages.clone();
                let packages =
                    tokio::time::timeout(Duration::from_secs(12), rx.wait_for(Option::is_some))
                        .await
                        .context("Timed out waiting for Steam licenses. Retry the mount.")?
                        .context("Steam disconnected before sending licenses")?
                        .clone()
                        .context("Missing Steam licenses")?;
                let mut ids = HashSet::new();
                let batches = stream::iter(
                    packages.chunks(100).map(<[_]>::to_vec).collect::<Vec<_>>(),
                )
                .map(|batch| async move { self.client.pics_get_product_info(&[], &batch).await })
                .buffered(4);
                tokio::pin!(batches);
                while let Some(result) = batches.next().await {
                    let info = result.context("Steam license lookup failed. Retry the mount.")?;
                    for package in info.packages.values() {
                        ids.extend(
                            package.key_values["appids"]
                                .children()
                                .iter()
                                .filter_map(|v| v.as_u32())
                                .filter(|id| *id != 0),
                        );
                    }
                }
                Ok(ids)
            })
            .await
    }

    pub async fn games(&self) -> Result<Vec<(u32, String)>> {
        let response: CPlayerGetOwnedGamesResponse = self
            .client
            .call_service(
                "Player.GetOwnedGames#1",
                CPlayerGetOwnedGamesRequest {
                    steamid: Some(self.profile.parse()?),
                    include_appinfo: Some(true),
                    include_played_free_games: Some(true),
                    include_free_sub: Some(true),
                    skip_unvetted_apps: Some(false),
                    include_family_licenses: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        let mut games: Vec<_> = response
            .games
            .into_iter()
            .filter(|g| g.appid() > 0)
            .map(|g| (g.appid() as u32, g.name().to_owned()))
            .collect();
        // OwnedGames excludes some software and music. Resolve additional
        // standalone titles from this session's package grants, never DLC.
        let extra = async {
            let known: HashSet<_> = games.iter().map(|g| g.0).collect();
            let owned = self.grants().await?;
            let mut ids: Vec<_> = owned.difference(&known).copied().collect();
            ids.sort_unstable();
            let batches = stream::iter(ids.chunks(64))
                .map(|batch| self.products(batch))
                .buffered(4);
            tokio::pin!(batches);
            while let Some(result) = batches.next().await {
                let info = result.context("Steam catalog request failed. Retry the mount.")?;
                for (id, app) in info.apps {
                    let common = &app.key_values["common"];
                    let kind = common["type"]
                        .as_str()
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    if kind == "dlc"
                        && let Some(parent) = common["parent"].as_u32().filter(|n| *n != 0)
                    {
                        self.children.write().entry(parent).or_default().insert(id);
                        continue;
                    }
                    if !matches!(
                        kind.as_str(),
                        "music" | "application" | "game" | "demo" | "video" | "tool"
                    ) {
                        continue;
                    }
                    let Some(name) = common["name"].as_str().filter(|v| !v.is_empty()) else {
                        continue;
                    };
                    let plan = Plan::parse(&app.key_values, owned);
                    if !plan.jobs.iter().any(|j| j.selected)
                        || (kind == "tool" && plan.executables.is_empty())
                    {
                        continue;
                    }
                    // prime() resolves separately published DLC before caching this plan.
                    games.push((id, name.to_owned()));
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(35), extra)
            .await
            .context("Steam catalog timed out. Retry the mount.")??;
        Ok(games)
    }
    pub fn restore_dlc(&self, app: u32, kv: &KeyValue) {
        if kv["appid"].as_u32() == Some(app)
            && let Some(plan) = self.plans.write().get_mut(&app)
        {
            Arc::make_mut(plan).configure(kv);
        }
    }
    pub fn select_installed(&self, app: u32, kv: &KeyValue) -> bool {
        let mut plans = self.plans.write();
        let Some(plan) = plans.get_mut(&app) else {
            return false;
        };
        if kv["appid"].as_u32() != Some(app) {
            return false;
        }
        let plan = Arc::make_mut(plan);
        plan.configure(kv);
        if plan.build == 0
            || kv["StateFlags"].as_u32() != Some(4)
            || kv["buildid"].as_u64() != Some(plan.build)
            || kv["installdir"].as_str() != Some(plan.install.as_str())
        {
            return false;
        }
        let depots = &kv["InstalledDepots"];
        let selected =
            |j: &Job| depots[j.id.to_string().as_str()]["manifest"].as_u64() == Some(j.gid);
        if depots.children().is_empty()
            || plan.jobs.iter().filter(|j| selected(j)).count() != depots.children().len()
        {
            return false;
        }
        if let Some(lang) = kv["UserConfig"]["language"].as_str().filter(|l| {
            !l.is_empty()
                && l.len() < 64
                && l.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        }) {
            plan.language = lang.to_owned();
        }
        for job in &mut plan.jobs {
            job.selected = selected(job) && job.eligible && !plan.disabled.contains(&job.dlc);
        }
        true
    }
    pub fn tool(&self, app: u32) -> bool {
        self.plans.read().get(&app).is_some_and(|p| p.tool)
    }
    pub fn music(&self, app: u32) -> bool {
        self.plans.read().get(&app).is_some_and(|p| p.music)
    }

    // Batch the two Steam product-info round trips across many titles. Retain
    // only the public manifest identities, logical sizes and Windows launch paths.
    async fn products(
        &self,
        apps: &[u32],
    ) -> Result<steamwire::handlers::apps::PicsProductInfoResult> {
        let tokens = self.client.pics_get_access_tokens(apps, &[]).await?;
        let requests: Vec<_> = apps
            .iter()
            .map(|&id| PicsRequest {
                id,
                access_token: tokens
                    .app_access_tokens
                    .iter()
                    .find(|t| t.appid() == id)
                    .map_or(0, |t| t.access_token()),
            })
            .collect();
        Ok(self.client.pics_get_product_info(&requests, &[]).await?)
    }
    async fn release_plans(&self, ids: &[u32]) -> Result<std::collections::BTreeMap<u32, Plan>> {
        let info = self.products(ids).await?;
        let owned = self.grants().await?;
        let mut plans = std::collections::BTreeMap::new();
        let mut parents = std::collections::BTreeMap::<u32, Vec<u32>>::new();
        for (app, entry) in info.apps {
            let kv = &entry.key_values;
            let mut candidates = self.children.read().get(&app).cloned().unwrap_or_default();
            candidates.extend(
                kv["extended"]["listofdlc"]
                    .as_str()
                    .unwrap_or_default()
                    .split(',')
                    .filter_map(|s| s.trim().parse::<u32>().ok())
                    .filter(|id| owned.contains(id)),
            );
            for dlc in candidates {
                parents.entry(dlc).or_default().push(app);
            }
            plans.insert(app, Plan::parse(kv, owned));
        }
        let children = parents.keys().copied().collect::<Vec<_>>();
        for batch in children.chunks(64) {
            let response = self.products(batch).await?;
            for id in batch {
                let Some(child) = response.apps.get(id) else {
                    continue;
                };
                for parent in &parents[id] {
                    if let Some(plan) = plans.get_mut(parent) {
                        plan.include_dlc(*id, &child.key_values, owned);
                    }
                }
            }
        }
        Ok(plans)
    }
    pub async fn prime(&self, apps: &[u32]) -> Result<()> {
        let ids: Vec<_> = apps
            .iter()
            .copied()
            .filter(|id| !self.plans.read().contains_key(id))
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        for (id, plan) in self.release_plans(&ids).await? {
            self.plans.write().entry(id).or_insert(Arc::new(plan));
        }
        Ok(())
    }
    pub async fn check_release(&self, app: u32) -> Result<()> {
        let latest = self
            .release_plans(&[app])
            .await?
            .remove(&app)
            .context("Steam could not verify the current game release. Retry the launch.")?;
        let mounted = self
            .plans
            .read()
            .get(&app)
            .cloned()
            .context("Missing mounted release")?;
        ensure!(
            mounted.same_release(&latest),
            "Steam published a different release. Unmount and remount the library to stream it."
        );
        Ok(())
    }
    pub fn install_record(&self, app: u32) -> Option<InstallRecord> {
        let plans = self.plans.read();
        let p = plans.get(&app)?;
        let depots: Vec<_> = p
            .jobs
            .iter()
            .filter(|j| j.selected)
            .map(|j| (j.id, j.gid, j.size))
            .collect();
        if p.build == 0 || depots.is_empty() || (!p.music && p.executables.is_empty()) {
            return None;
        }
        Some(InstallRecord {
            disabled: p.disabled.clone(),
            optional: p.optional.clone(),
            owners: p
                .jobs
                .iter()
                .filter(|j| j.selected && j.dlc != 0)
                .map(|j| (j.id, j.dlc))
                .collect(),
            language: p.language.clone(),
            build: p.build,
            dir: p.install.clone(),
            depots,
        })
    }
    pub fn install_dir(&self, app: u32) -> Option<String> {
        self.plans.read().get(&app).map(|p| p.install.clone())
    }
    pub fn has_child_depots(&self, app: u32) -> bool {
        self.plans
            .read()
            .get(&app)
            .is_some_and(|p| p.jobs.iter().any(|j| j.selected && j.dlc != 0))
    }
    pub fn version(&self, app: u32) -> Option<Vec<(u32, u64)>> {
        self.plans.read().get(&app).map(|p| {
            p.jobs
                .iter()
                .filter(|j| j.selected)
                .map(|j| (j.id, j.gid))
                .collect()
        })
    }
    pub fn estimate(&self, app: u32) -> Option<u64> {
        self.plans.read().get(&app).map(|p| {
            p.jobs
                .iter()
                .filter(|j| j.selected)
                .fold(0u64, |sum, j| sum.saturating_add(j.size))
        })
    }
    pub async fn load(&self, app: u32, only: Option<u32>) -> Result<Content> {
        while_signed_in(&self.status, async {
            let access = self.authorize(app, only).await?;
            ensure!(!access.depots.is_empty(), "No accessible Windows depots");
            access.download().await
        })
        .await
    }
    pub async fn authorize(&self, app: u32, only: Option<u32>) -> Result<Access> {
        let metadata = async {
            if !self.plans.read().contains_key(&app) {
                self.prime(&[app]).await?;
            }
            self.plans.read().get(&app).cloned().context("No app info")
        };
        let discovery = self.servers.get_or_try_init(|| async {
            let servers = self.client.get_servers_for_steam_pipe(None, None).await?;
            ensure!(!servers.is_empty(), "No content servers");
            Ok::<_, anyhow::Error>(servers)
        });
        let (plan, servers) = tokio::try_join!(metadata, discovery)?;
        let jobs: Vec<_> = plan
            .jobs
            .iter()
            .filter(|j| only.map_or(j.selected, |id| j.id == id))
            .map(|j| (j.id, j.gid, j.source.unwrap_or(app)))
            .collect();
        let mut servers = servers.clone();
        let mut requested = jobs.len();
        servers.retain(|s| {
            s.is_https()
                && matches!(s.server_type.as_str(), "CDN" | "SteamCache")
                && !s.host.is_empty()
                && !s.vhost.is_empty()
        });
        servers.sort_by(|a, b| a.weighted_load.total_cmp(&b.weighted_load));
        let mut hosts = std::collections::HashSet::new();
        servers.retain(|s| hosts.insert(s.host.clone()));
        ensure!(!servers.is_empty(), "No authorized HTTPS content server");
        let servers: Arc<[Server]> = servers.into();
        let mut loads = stream::iter(jobs)
            .map(|(id, gid, app)| {
                let client = self.client.clone();
                let servers = servers.clone();
                let cdn = self.cdn.clone();
                async move {
                    let servers: Arc<[Server]> = if servers
                        .iter()
                        .all(|s| s.allowed_app_ids.is_empty() || s.allowed_app_ids.contains(&app))
                    {
                        servers
                    } else {
                        servers
                            .iter()
                            .filter(|s| {
                                s.allowed_app_ids.is_empty() || s.allowed_app_ids.contains(&app)
                            })
                            .cloned()
                            .collect::<Vec<_>>()
                            .into()
                    };
                    ensure!(!servers.is_empty(), "No CDN server for the selected depot");
                    let key = match client.get_depot_decryption_key(id, app).await {
                        Ok(key) => key,
                        Err(Error::Steam(EResult::AccessDenied | EResult::Blocked))
                            if only.is_none() =>
                        {
                            eprintln!("Restricted depot {id} skipped");
                            return Ok(None);
                        }
                        Err(e) => return Err(e.into()),
                    };
                    let depot = Arc::new(Depot {
                        status: self.status.clone(),
                        client,
                        id,
                        app,
                        key: Zeroizing::new(key),
                        tokens: Mutex::default(),
                        servers,
                        cdn,
                        routes: Default::default(),
                    });
                    Ok::<_, anyhow::Error>(Some((depot, gid)))
                }
            })
            .buffered(4);
        let mut result = Vec::new();
        while let Some(item) = loads.next().await {
            if let Some(pair) = item? {
                result.push(pair)
            }
        }
        // A DLC app grant does not always include its separately published
        // depots. Exclude only wholly denied child apps; a missing base depot
        // or a partially authorized child must still prevent registration.
        if only.is_none() && result.len() != requested {
            let allowed: HashSet<_> = result.iter().map(|(d, _)| d.id).collect();
            let reachable: HashSet<_> = plan
                .jobs
                .iter()
                .filter(|j| allowed.contains(&j.id))
                .map(|j| j.dlc)
                .collect();
            if let Some(current) = self.plans.write().get_mut(&app) {
                for job in &mut Arc::make_mut(current).jobs {
                    if job.selected && job.dlc != 0 && !reachable.contains(&job.dlc) {
                        job.selected = false;
                        requested -= 1;
                    }
                }
            }
        }
        Ok(Access {
            restricted: requested - result.len(),
            depots: result,
            executables: plan.executables.clone(),
        })
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.client.disconnect();
    }
}

pub(crate) fn disabled_dlc(kv: &KeyValue) -> Vec<u32> {
    dlc_list(kv, "DisabledDLC")
}
pub(crate) fn optional_dlc(kv: &KeyValue) -> Vec<u32> {
    dlc_list(kv, "OptionalDLC")
}
fn dlc_list(kv: &KeyValue, key: &str) -> Vec<u32> {
    let mut ids: Vec<_> = kv["UserConfig"][key]
        .as_str()
        .or_else(|| kv["MountedConfig"][key].as_str())
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .filter(|id| *id != 0)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn compatible(d: &KeyValue) -> bool {
    let c = &d["config"];
    let os = c["oslist"].as_str().unwrap_or("");
    (os.is_empty()
        || os
            .split(',')
            .any(|p| p.trim().eq_ignore_ascii_case("windows")))
        && matches!(c["osarch"].as_str(), None | Some("" | "64"))
        && matches!(c["language"].as_str(), None | Some("" | "english"))
        && c["realm"]
            .as_str()
            .is_none_or(|realm| realm.is_empty() || realm.eq_ignore_ascii_case("steamglobal"))
        && !c["lowviolence"].as_bool().unwrap_or(false)
        && !d["sharedinstall"].as_bool().unwrap_or(false)
        && d["depotfromapp"].as_u32() != Some(228980)
}
pub struct Depot {
    status: Status,
    client: SteamClient,
    app: u32,
    pub id: u32,
    key: Zeroizing<Vec<u8>>,
    cdn: CdnClient,
    servers: Arc<[Server]>,
    tokens: Mutex<std::collections::HashMap<String, (u32, String)>>,
    routes: parking_lot::Mutex<Routes>,
}

#[derive(Default)]
struct Routes {
    lanes: [Lane; 4],
    clock: u64,
}
#[derive(Default)]
struct Lane {
    busy: usize,
    last: u64,
    estimate: f64,
}
impl Routes {
    fn select(&mut self, count: usize) -> usize {
        self.clock += 1;
        let score = |r: &Lane| {
            let cost = if self.clock - r.last > 128 && r.busy == 0 {
                0.0
            } else if r.estimate == 0.0 {
                35.0
            } else {
                r.estimate
            };
            cost * (1.0 + r.busy as f64 * 0.55)
        };
        let idx = (0..count.min(4))
            .min_by(|&i, &j| score(&self.lanes[i]).total_cmp(&score(&self.lanes[j])))
            .unwrap_or_default();
        let r = &mut self.lanes[idx];
        r.busy += 1;
        r.last = self.clock;
        idx
    }
    fn finish(&mut self, i: usize, elapsed: Duration, len: u32, ok: bool) {
        let r = &mut self.lanes[i];
        r.busy -= 1;
        let cost = (elapsed.as_secs_f64() * 1000.0 / (0.45 + 0.55 * len as f64 / 786432.0))
            .clamp(2.0, 250.0);
        r.estimate = if !ok {
            250.0
        } else if r.estimate == 0.0 {
            cost.min(65.0)
        } else {
            r.estimate + (cost - r.estimate) * if cost < r.estimate { 0.25 } else { 0.08 }
        };
    }
}

impl Depot {
    async fn token(&self, s: &Server, request: bool) -> Result<Option<String>> {
        let mut map = self.tokens.lock().await;
        if let Some((expires, token)) = map.get(&s.host)
            && u64::from(*expires) > UNIX_EPOCH.elapsed()?.as_secs() + 30
        {
            return Ok(Some(token.clone()));
        }
        if !request {
            return Ok(None);
        }
        let auth = self
            .client
            .get_cdn_auth_token(self.app, self.id, &s.host)
            .await?;
        map.insert(s.host.clone(), (auth.expiration, auth.token.clone()));
        Ok(Some(auth.token))
    }
    async fn manifest(&self, gid: u64, code: u64) -> Result<DepotManifest> {
        for s in self.servers.iter().take(3) {
            for retry in [false, true] {
                let token = self.token(s, retry).await?;
                match self
                    .cdn
                    .download_manifest(
                        self.id,
                        gid,
                        code,
                        s,
                        Some(&self.key),
                        None,
                        token.as_deref(),
                    )
                    .await
                {
                    Ok(m) => {
                        ensure!(
                            m.manifest_gid == gid
                                && m.depot_id == self.id
                                && !m.filenames_encrypted,
                            "Unexpected manifest"
                        );
                        return Ok(m);
                    }
                    Err(Error::HttpStatus(403)) if !retry => continue,
                    Err(_) => break,
                }
            }
        }
        bail!("Manifest request failed for depot {}", self.id)
    }
    pub async fn fetch(&self, c: &ChunkData) -> Result<(Vec<u8>, Duration, Duration)> {
        use sha1::{Digest, Sha1};
        let started = Instant::now();
        let lane = self.routes.lock().select(self.servers.len());
        let result = while_signed_in(&self.status, self.download(c, lane)).await;
        let network = started.elapsed();
        self.routes
            .lock()
            .finish(lane, network, c.compressed_length, result.is_ok());
        let raw = result?;
        #[cfg(test)]
        assert_eq!(raw.len(), c.compressed_length as usize);
        let chunk = c.clone();
        let key = self.key.clone();
        let start = Instant::now();
        let bytes = tokio::task::spawn_blocking(move || {
            let bytes = steamwire::cdn::chunk::process_to_vec(&chunk, &raw, &key)?;
            ensure!(
                bytes.len() == chunk.uncompressed_length as usize
                    && Sha1::digest(&bytes)[..] == chunk.chunk_id[..],
                "Chunk validation failed"
            );
            Ok::<_, anyhow::Error>(bytes)
        })
        .await??;
        ensure!(self.status.borrow().is_none(), "Steam session ended");
        Ok((bytes, network, start.elapsed()))
    }
    async fn download(&self, c: &ChunkData, lane: usize) -> Result<Vec<u8>> {
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(150 << attempt)).await
            }
            let i = (lane + attempt) % self.servers.len();
            let s = &self.servers[i];
            for retry in [false, true] {
                let token = self.token(s, retry).await?;
                let result = self
                    .cdn
                    .download_depot_chunk(self.id, c, s, None, None, token.as_deref())
                    .await;
                match result {
                    Ok(raw) => return Ok(raw),
                    Err(Error::HttpStatus(403)) if !retry => continue,
                    Err(Error::HttpStatus(400..=499)) => bail!("CDN refused chunk"),
                    Err(_) => break,
                }
            }
        }
        bail!("Chunk fetch failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn optional_install_and_region_filters() {
        let kv=KeyValue::parse_text(r#""appinfo" { "depots" {
            "1" { "config" { "realm" "steamchina" } "manifests" { "public" { "gid" "12" } } }
            "2" { "dlcappid" "77" "config" { "optionaldlc" "77" } "manifests" { "public" { "gid" "13" } } }
        } }"#).unwrap();
        let mut p = Plan::parse(&kv, &HashSet::from([77]));
        assert!(p.jobs.iter().all(|j| !j.selected));
        p.configure(
            &KeyValue::parse_text(r#""AppState" { "UserConfig" { "OptionalDLC" "77" } }"#).unwrap(),
        );
        assert!(!p.jobs[0].selected && p.jobs[1].selected);
    }
    #[test]
    fn separate_dlc_uses_its_own_app_and_respects_disabled_selection() {
        let base = KeyValue::parse_text(
            r#""appinfo" { "depots" {
            "10" { "depotfromapp" "3" "manifests" { "public" { "gid" "50" } } }
            "11" { "depotfromapp" "4" "sharedinstall" "1" "manifests" { "public" { "gid" "51" } } }
        } }"#,
        )
        .unwrap();
        let child = KeyValue::parse_text(
            r#""appinfo" { "common" { "type" "DLC" } "depots" {
            "10" { "manifests" { "public" { "gid" "60" } } }
            "20" { "manifests" { "public" { "gid" "61" } } }
        } }"#,
        )
        .unwrap();
        let owned = HashSet::from([5]);
        let mut p = Plan::parse(&base, &owned);
        p.include_dlc(6, &child, &owned);
        assert_eq!(p.jobs.len(), 2);
        p.include_dlc(5, &child, &owned);
        assert_eq!(p.jobs.len(), 3);
        assert_eq!(p.jobs[0].gid, 50);
        assert!(p.jobs[0].selected && !p.jobs[1].selected);
        assert_eq!(p.jobs[2].source, Some(5));
        assert!(p.jobs[2].selected);
        p.set_disabled(vec![5]);
        assert!(!p.jobs[2].selected);
    }
    #[test]
    fn public_release_changes_invalidate_mounted_files() {
        let app = KeyValue::parse_text(
            r#""appinfo" { "depots" {
            "branches" { "public" { "buildid" "42" } "beta" { "buildid" "55" } }
            "1" { "manifests" { "public" { "gid" "10" } "beta" { "gid" "20" } } }
        } }"#,
        )
        .unwrap();
        let mounted = Plan::parse(&app, &HashSet::new());
        assert_eq!((mounted.build, mounted.jobs[0].gid), (42, 10));
        let mut next = mounted.clone();
        assert!(mounted.same_release(&next));
        next.build += 1;
        assert!(!mounted.same_release(&next));
        next.build = mounted.build;
        next.jobs[0].gid += 1;
        assert!(!mounted.same_release(&next));
    }
    #[test]
    fn licensed_windows_dlc_only() {
        let kv = KeyValue::parse_text(r#""appinfo" { "depots" {
            "1" { "manifests" { "public" { "gid" "10" } } }
            "2" { "dlcappid" "42" "manifests" { "public" { "gid" "20" } } }
            "3" { "dlcappid" "43" "manifests" { "public" { "gid" "30" } } }
            "4" { "dlcappid" "42" "config" { "oslist" "linux" } "manifests" { "public" { "gid" "40" } } }
        } }"#).unwrap();
        let mut p = Plan::parse(&kv, &HashSet::from([42]));
        p.set_disabled(vec![42]);
        assert_eq!(p.jobs.iter().filter(|j| j.selected).count(), 1);
        p.set_disabled(vec![]);
        assert_eq!(
            p.jobs
                .iter()
                .filter(|j| j.selected)
                .map(|j| j.id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
    }
    #[tokio::test]
    #[ignore = "requires a saved login and Steam metadata access"]
    async fn licensed_depot_catalog() -> Result<()> {
        let session = Session::connect(SignIn::Saved, None).await?;
        let games = session.games().await?;
        let ids = games.iter().map(|g| g.0).collect::<Vec<_>>();
        stream::iter(ids.chunks(64))
            .for_each_concurrent(4, |batch| async {
                let _ = session.prime(batch).await;
            })
            .await;
        let owned = session.grants().await?;
        let selected = {
            let plans = session.plans.read();
            plans
                .iter()
                .filter_map(|(&id, p)| {
                    let n = p.jobs.iter().filter(|j| j.selected && j.dlc != 0).count();
                    assert!(
                        p.jobs
                            .iter()
                            .all(|j| !j.selected || j.dlc == 0 || owned.contains(&j.dlc))
                    );
                    (n > 0).then_some((id, n))
                })
                .collect::<Vec<_>>()
        };
        println!(
            "DLC stats: {} grants, {} parents, {} depots",
            owned.len(),
            selected.len(),
            selected.iter().map(|p| p.1).sum::<usize>()
        );
        ensure!(!owned.is_empty(), "No package grants returned");
        Ok(())
    }
    #[test]
    fn steam_logoff_packet_requests_fresh_login() {
        use steamwire::{Event, Packet, ProtoMsg, protos::steam::CMsgClientLoggedOff};
        let msg = ProtoMsg::new(
            EMsg::ClientLoggedOff,
            CMsgClientLoggedOff {
                eresult: Some(EResult::Revoked.0),
            },
        );
        let packet = Packet::parse(msg.encode().into()).unwrap();
        assert_eq!(
            SessionEnd::from_event(Event::Message(packet)),
            Some(SessionEnd::SignedOut)
        );
        assert_eq!(
            SessionEnd::from_event(Event::Disconnected {
                user_initiated: false
            }),
            Some(SessionEnd::Offline)
        );
        assert_eq!(SessionEnd::from_event(Event::Lagged(1)), None);
    }
    #[test]
    fn lost_network_is_not_revocation() {
        for e in [
            EResult::Revoked,
            EResult::Expired,
            EResult::AccessDenied,
            EResult::LoggedInElsewhere,
            EResult::CachedCredentialInvalid,
            EResult::LogonSessionReplaced,
        ] {
            assert_eq!(SessionEnd::from_result(e), SessionEnd::SignedOut);
        }
        for e in [
            EResult::NoConnection,
            EResult::Timeout,
            EResult::RateLimitExceeded,
            EResult::ServiceUnavailable,
            EResult::TryAnotherCM,
        ] {
            assert_eq!(SessionEnd::from_result(e), SessionEnd::Offline);
        }
    }
    #[tokio::test]
    async fn logoff_cancels_pending_and_future_downloads() {
        let (signal, status) = tokio::sync::watch::channel(None);
        let work = while_signed_in(&status, async {
            signal.send_replace(Some(SessionEnd::SignedOut));
            std::future::pending::<Result<()>>().await
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(1), work)
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            while_signed_in::<()>(&status, async { panic!("download after logout") })
                .await
                .is_err()
        );
    }
}
