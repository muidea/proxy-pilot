use eframe::egui;
use proxy_model::*;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

#[path = "ui.rs"]
mod ui;
use ui::{Page, UiState};

const MAX_PENDING: usize = 32;
#[derive(Clone, PartialEq, Eq)]
struct EditorContext {
    epoch: u64,
    selected: String,
    profile: String,
    revision: String,
    json_hash: String,
    core: String,
    assets: String,
    mode: ProxyMode,
    http_tag: String,
    validation_epoch: u64,
    runtime_generation: Option<String>,
    supervisor_epoch: Option<String>,
}
impl EditorContext {
    fn same_draft(&self, other: &Self) -> bool {
        self.epoch == other.epoch
            && self.selected == other.selected
            && self.profile == other.profile
            && self.json_hash == other.json_hash
    }
}
#[derive(Clone, PartialEq, Eq)]
struct SettingsContext {
    epoch: u64,
    edit_epoch: u64,
    core: String,
    assets: String,
    start_on_logon: bool,
    connect_on_start: bool,
    restore_last_state: bool,
}
struct Pending {
    context: EditorContext,
    settings_context: Option<SettingsContext>,
    poll: Option<&'static str>,
    submitted_json: Option<String>,
    asset_root: String,
    auto_apply: bool,
}
struct DependencyJob {
    response: mpsc::Receiver<Result<crate::dependencies::Report>>,
    context: SettingsContext,
    asset_root: String,
    select: bool,
    version: String,
}

pub struct App {
    root: PathBuf,
    tx: mpsc::SyncSender<Request>,
    rx: mpsc::Receiver<(Command, Response)>,
    pending: HashMap<String, Pending>,
    view_epoch: u64,
    selected_profile: String,
    candidate_context: Option<EditorContext>,
    status: Option<Status>,
    profiles: Vec<ProfileSummary>,
    saved_json: String,
    profile_id: String,
    editor: String,
    revision: String,
    candidate: Option<Candidate>,
    core_path: String,
    asset_root: String,
    mode: ProxyMode,
    http_tag: String,
    message: String,
    logs: Vec<String>,
    busy: bool,
    last_poll: Instant,
    ui: UiState,
    settings: Settings,
    settings_epoch: u64,
    settings_edit_epoch: u64,
    dependency_job: Option<DependencyJob>,
    dependency_report: crate::dependencies::Report,
    dependency_version: String,
    dependency_message: String,
    dependency_repaint: Option<egui::Context>,
    appearance: crate::preferences::Appearance,
    route_host: String,
    route_inbound: String,
    route_network: String,
    route_result: String,
    confirm_apply: bool,
    exit: bool,
    shutdown_requested: bool,
    wakeup: Option<crate::wakeup::Wakeup>,
    activation: Option<crate::single_instance::ActivationHandle>,
    history: Vec<Generation>,
    failed_request: Option<String>,
    auto_update_enabled: bool,
    startup_background: bool,
    next_auto_check_at: Instant,
    update_check_manual: bool,
    update_rx: Option<mpsc::Receiver<crate::updater::UpdateEvent>>,
    update_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pending_update_launch: Option<(PathBuf, PathBuf)>,
    post_update_restore_core: bool,
    post_update_resume_ssh: Vec<String>,
    #[cfg(windows)]
    tray: Option<crate::tray::Tray>,
}
const SUPERVISOR_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const SUPERVISOR_EXIT_GRACE: Duration = Duration::from_secs(3);
const SUPERVISOR_POLL_INTERVAL: Duration = Duration::from_millis(100);

trait SpawnHandle {
    fn has_exited(&mut self) -> bool;
}

impl SpawnHandle for std::process::Child {
    fn has_exited(&mut self) -> bool {
        matches!(self.try_wait(), Ok(Some(_)) | Err(_))
    }
}

/// Ensures the background supervisor IPC endpoint is accepting requests before sending initial commands.
fn ensure_supervisor_ready<P, S>(
    mut probe: P,
    mut spawn: S,
    startup_timeout: Duration,
    exit_grace: Duration,
    poll_interval: Duration,
) -> bool
where
    P: FnMut() -> bool,
    S: FnMut() -> Option<Box<dyn SpawnHandle>>,
{
    if probe() {
        return true;
    }
    let mut child = spawn();
    let deadline = Instant::now() + startup_timeout;
    let mut exited_at = child.is_none().then(Instant::now);
    while Instant::now() < deadline {
        std::thread::sleep(poll_interval);
        if probe() {
            return true;
        }
        if let Some(proc) = child.as_mut()
            && proc.has_exited()
        {
            child = None;
            exited_at.get_or_insert_with(Instant::now);
        }
        if let Some(at) = exited_at
            && at.elapsed() >= exit_grace
        {
            break;
        }
    }
    false
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        root: PathBuf,
        background: bool,
        activation: Option<crate::single_instance::ActivationHandle>,
    ) -> Self {
        let (tx, requests) = mpsc::sync_channel::<Request>(MAX_PENDING);
        let (responses, rx) = mpsc::channel();
        let worker_root = root.clone();
        #[cfg(windows)]
        crate::icon::configure_taskbar(cc);
        let wakeup = crate::wakeup::Wakeup::new(cc);
        let worker_wakeup = wakeup.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let spawn_supervisor = || -> Option<Box<dyn SpawnHandle>> {
                let exe = std::env::current_exe().ok()?;
                let mut cmd = std::process::Command::new(exe);
                cmd.arg("--supervisor").arg("--data-dir").arg(&worker_root);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x08000000);
                }
                cmd.spawn()
                    .ok()
                    .map(|c| Box::new(c) as Box<dyn SpawnHandle>)
            };
            let ping = || {
                let req = Request::new(Command::GetStatus, None);
                runtime
                    .block_on(proxy_supervisor::ipc::call(&worker_root, &req))
                    .is_ok()
            };
            let mut last_ready = ensure_supervisor_ready(
                ping,
                spawn_supervisor,
                SUPERVISOR_STARTUP_TIMEOUT,
                SUPERVISOR_EXIT_GRACE,
                SUPERVISOR_POLL_INTERVAL,
            );
            let mut last_spawn_wait = Instant::now();
            while let Ok(request) = requests.recv() {
                let command = request.command.clone();
                let mut result =
                    runtime.block_on(proxy_supervisor::ipc::call(&worker_root, &request));
                if matches!(&result, Err(e) if e.code == "IO_ERROR")
                    && matches!(command, Command::GetStatus)
                    && (last_ready || last_spawn_wait.elapsed() >= Duration::from_secs(5))
                {
                    last_ready = ensure_supervisor_ready(
                        ping,
                        spawn_supervisor,
                        SUPERVISOR_STARTUP_TIMEOUT,
                        SUPERVISOR_EXIT_GRACE,
                        SUPERVISOR_POLL_INTERVAL,
                    );
                    last_spawn_wait = Instant::now();
                    if last_ready {
                        result =
                            runtime.block_on(proxy_supervisor::ipc::call(&worker_root, &request));
                    }
                }
                if result.is_ok() {
                    last_ready = true;
                }
                let response = match result {
                    Ok(r) => r,
                    Err(e) => {
                        if matches!(command, Command::GetStatus) {
                            last_ready = false;
                        }
                        Response {
                            request_id: request.request_id,
                            result: Err(Error::new("CONNECTION_LOST", e.to_string())),
                        }
                    }
                };
                if responses.send((command, response)).is_err() {
                    break;
                }
                worker_wakeup.request();
            }
        });
        let mut app = Self::with_channels(root, tx, rx);
        if let Some(handle) = &activation {
            handle.attach_wakeup(wakeup.clone());
        }
        app.activation = activation;
        app.wakeup = Some(wakeup.clone());
        app.ui.persistence = true;
        app.dependency_repaint = Some(cc.egui_ctx.clone());
        match crate::preferences::Appearance::load(&app.root) {
            Ok(appearance) => app.appearance = appearance,
            Err(error) => app.message = format!("无法读取外观设置：{error}"),
        }
        app.appearance.apply(&cc.egui_ctx);
        ui::configure(&cc.egui_ctx);
        match crate::workspace::Workspace::load(&app.root) {
            Ok(workspace) => app.ui.workspace = workspace,
            Err(error) => {
                app.ui.workspace_valid = false;
                app.message = format!("界面资料无法读取，原文件已保留：{error}");
            }
        }
        app.auto_update_enabled = true;
        app.startup_background = background;
        app.load_post_update_feedback();
        #[cfg(windows)]
        {
            app.tray = crate::tray::Tray::new(wakeup).ok();
            let open_requested = app
                .activation
                .as_ref()
                .is_some_and(crate::single_instance::ActivationHandle::take_open);
            if background && app.tray.is_some() && !open_requested {
                // `eframe` always reveals the viewport after rendering frame 1; cloak via DWM until frame 2 hides it.
                app.ui.background_hide = ui::BackgroundHide::HideAfterFirstFrame;
                if let Some(wakeup) = &app.wakeup {
                    wakeup.set_cloaked(true);
                }
            } else if app.tray.is_none() || open_requested {
                cc.egui_ctx
                    .send_viewport_cmd(egui::ViewportCommand::Visible(true));
                if open_requested {
                    cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = background;
        app.send(Command::GetStatus);
        app.refresh_profiles();
        app.send(Command::GetSettings);
        app
    }
    fn with_channels(
        root: PathBuf,
        tx: mpsc::SyncSender<Request>,
        rx: mpsc::Receiver<(Command, Response)>,
    ) -> Self {
        Self {
            root: root.clone(),
            tx,
            rx,
            pending: HashMap::new(),
            view_epoch: 0,
            selected_profile: String::new(),
            candidate_context: None,
            status: None,
            profiles: vec![],
            saved_json: String::new(),
            profile_id: String::new(),
            editor: String::new(),
            revision: String::new(),
            candidate: None,
            core_path: String::new(),
            asset_root: ".".into(),
            mode: ProxyMode::Direct,
            http_tag: "http-in".into(),
            message: "正在连接后台…".into(),
            logs: vec![],
            busy: false,
            last_poll: Instant::now(),
            ui: UiState::default(),
            settings: Settings::default(),
            settings_epoch: 0,
            settings_edit_epoch: 0,
            dependency_job: None,
            dependency_report: crate::dependencies::Report::default(),
            dependency_version: crate::dependencies::DEFAULT_VERSION.into(),
            dependency_message: String::new(),
            dependency_repaint: None,
            appearance: crate::preferences::Appearance::default(),
            route_host: "example.com".into(),
            route_inbound: "http-in".into(),
            route_network: "tcp".into(),
            route_result: String::new(),
            confirm_apply: false,
            exit: false,
            shutdown_requested: false,
            wakeup: None,
            activation: None,
            history: vec![],
            failed_request: None,
            auto_update_enabled: false,
            startup_background: false,
            next_auto_check_at: Instant::now() + crate::updater::AUTO_CHECK_DELAY,
            update_check_manual: false,
            update_rx: None,
            update_cancel: None,
            pending_update_launch: None,
            post_update_restore_core: false,
            post_update_resume_ssh: vec![],
            #[cfg(windows)]
            tray: None,
        }
    }
    fn context(&self) -> EditorContext {
        EditorContext {
            epoch: self.view_epoch,
            selected: self.selected_profile.clone(),
            profile: self.profile_id.clone(),
            revision: self.revision.clone(),
            json_hash: hash(self.editor.as_bytes()),
            core: self.core_path.clone(),
            assets: self.asset_root.clone(),
            mode: self.mode,
            http_tag: self.http_tag.clone(),
            validation_epoch: self.ui.validation_epoch,
            runtime_generation: self
                .status
                .as_ref()
                .and_then(|s| s.generation.as_ref().map(|g| g.id.clone())),
            supervisor_epoch: self.status.as_ref().map(|s| s.supervisor_epoch.clone()),
        }
    }
    fn invalidate_candidate(&mut self) {
        self.ui.validation_epoch = self.ui.validation_epoch.wrapping_add(1);
        self.ui.pending_auto_apply = false;
        self.ui.preview_open = false;
        self.candidate = None;
        self.candidate_context = None;
        self.confirm_apply = false;
    }
    fn settings_context(&self) -> SettingsContext {
        SettingsContext {
            epoch: self.settings_epoch,
            edit_epoch: self.settings_edit_epoch,
            core: self.core_path.clone(),
            assets: self.asset_root.clone(),
            start_on_logon: self.settings.start_on_logon,
            connect_on_start: self.settings.connect_on_start,
            restore_last_state: self.settings.restore_last_state,
        }
    }
    fn settings_edited(&mut self) {
        self.settings_edit_epoch = self.settings_edit_epoch.wrapping_add(1);
        self.ui.settings_dirty = true;
        self.invalidate_candidate();
    }
    fn candidate_matches(&self) -> bool {
        self.ui.number_inputs.is_empty()
            && self.candidate.as_ref().is_some_and(|c| {
                c.profile_id == self.profile_id
                    && c.base_revision == self.revision
                    && c.revision == hash(self.editor.as_bytes())
            })
            && self
                .candidate_context
                .as_ref()
                .is_some_and(|context| *context == self.context())
    }
    fn has_insecure_tls(value: &serde_json::Value) -> bool {
        value
            .get("outbounds")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .any(|node| {
                node.pointer("/streamSettings/tlsSettings/allowInsecure")
                    .and_then(|v| v.as_bool())
                    == Some(true)
            })
    }
    pub(in crate::app) fn has_exposed_port_forward(value: &serde_json::Value) -> bool {
        let tags = crate::port_forward::dokodemo_tags(value);
        value
            .get("inbounds")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .any(|inbound| {
                inbound
                    .get("tag")
                    .and_then(|t| t.as_str())
                    .is_some_and(|t| tags.contains(t))
                    && !crate::port_forward::is_loopback_listen(
                        inbound
                            .get("listen")
                            .and_then(|l| l.as_str())
                            .unwrap_or(crate::port_forward::LISTEN_LAN),
                    )
            })
    }
    fn should_confirm_preview(&self, c: &Candidate) -> bool {
        if !c.resources.complete || !c.resources.dynamic.is_empty() {
            return true;
        }
        if proxy_config::parse_document(self.editor.as_bytes())
            .is_ok_and(|v| Self::has_insecure_tls(&v) || Self::has_exposed_port_forward(&v))
        {
            return true;
        }
        let prev_mode = self
            .status
            .as_ref()
            .and_then(|s| s.generation.as_ref())
            .map(|g| g.proxy_mode)
            .unwrap_or(ProxyMode::Direct);
        prev_mode == ProxyMode::Direct && self.mode != ProxyMode::Direct
    }
    #[cfg(test)]
    fn accept_candidate(&mut self, c: Candidate) {
        self.accept_candidate_with_mode(c, false);
    }
    fn accept_candidate_with_mode(&mut self, c: Candidate, auto_apply: bool) {
        if c.profile_id == self.profile_id
            && c.base_revision == self.revision
            && c.revision == hash(self.editor.as_bytes())
        {
            self.candidate_context = Some(self.context());
            self.candidate = Some(c.clone());
            self.confirm_apply = true;
            let pac = if self.mode == ProxyMode::Pac {
                let editor = self.editor.clone();
                let preferred = self.http_tag.clone();
                Some(self.compiled_pac_draft_for(&c.profile_id, &editor, Some(&preferred)))
            } else {
                None
            };
            if auto_apply && !self.should_confirm_preview(&c) {
                self.ui.preview_open = false;
                self.message = format!("Core 校验通过（{}），正在应用…", c.core.version);
                self.send(Command::ApplyProfile {
                    candidate_id: c.id,
                    candidate_digest: c.digest,
                    proxy_mode: self.mode,
                    http_inbound_tag: self.http_tag.clone(),
                    pac,
                });
            } else {
                self.ui.preview_open = true;
            }
        } else {
            self.invalidate_candidate();
            self.message = "候选与当前草稿不一致，请重新检查".into();
        }
    }
    fn refresh_profiles(&mut self) {
        self.send(Command::ListProfileSummaries {
            after: None,
            limit: 100,
        });
    }
    #[cfg_attr(not(windows), allow(dead_code))]
    fn tray_status(&self) -> String {
        let Some(status) = &self.status else {
            return "未读取".into();
        };
        let core = match status.core_state.as_str() {
            "Running" => "运行中",
            "Degraded" => "等待恢复",
            _ => "已停止",
        };
        let proxy = match status.proxy_state.as_str() {
            "Owned" => "系统代理已接管",
            "Released" => "系统代理已释放",
            "Conflict" => "代理冲突",
            "RecoveryRequired" => "代理恢复受限",
            _ => "未接管系统代理",
        };
        format!("{core} · {proxy}")
    }
    pub(in crate::app) fn pac_draft(&self) -> PacDraft {
        self.pac_draft_for(&self.profile_id)
    }
    pub(in crate::app) fn pac_draft_for(&self, profile: &str) -> PacDraft {
        self.ui
            .workspace
            .pac
            .get(profile)
            .cloned()
            .unwrap_or_default()
    }
    /// Mode switches apply to the committed generation, not the profile being edited.
    #[cfg(test)]
    pub(in crate::app) fn running_pac_draft(&self) -> PacDraft {
        self.committed_id()
            .map(|profile| self.pac_draft_for(profile))
            .unwrap_or_default()
    }
    pub(in crate::app) fn active_pac_target(&self) -> (String, String) {
        let profile_id = self
            .committed_id()
            .map(str::to_owned)
            .unwrap_or_else(|| self.profile_id.clone());
        let json = if profile_id == self.profile_id {
            self.editor.clone()
        } else if let Some(runtime) = self.ui.runtime.as_ref().filter(|r| {
            self.status
                .as_ref()
                .and_then(|s| s.generation.as_ref())
                .is_some_and(|g| g.id == r.generation_id && g.candidate.profile_id == profile_id)
        }) {
            runtime.json.clone()
        } else if let Some(draft) = self.ui.drafts.get(&profile_id) {
            draft.json.clone()
        } else if let Some(cached) = self.ui.profile_cache.get(&profile_id) {
            cached.json.clone()
        } else {
            self.editor.clone()
        };
        (profile_id, json)
    }
    pub(in crate::app) fn pac_endpoint_in(
        &self,
        config_json: &str,
        preferred_tag: Option<&str>,
    ) -> std::result::Result<(String, std::net::SocketAddr), String> {
        if config_json.trim().is_empty() {
            return Err("尚未选择配置；请先在配置页添加或打开配置。".into());
        }
        let value = serde_json::from_str::<serde_json::Value>(config_json)
            .map_err(|error| format!("当前 JSON 无法解析：{error}"))?;
        let candidates: Vec<String> = value
            .get("inbounds")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter(|v| matches!(v["protocol"].as_str(), Some("http" | "mixed")))
            .filter_map(|v| v["tag"].as_str())
            .map(str::to_owned)
            .collect();
        if candidates.is_empty() {
            return Err(
                "当前配置没有 HTTP 或 Mixed 入站；请先在配置的本地入口中添加回环或 0.0.0.0 监听且无认证的入口。"
                    .into(),
            );
        }
        // Prefer the selected tag, but recover automatically when an inbound is added or renamed.
        let mut order = Vec::with_capacity(candidates.len());
        if let Some(preferred) = preferred_tag
            && candidates.iter().any(|tag| tag == preferred)
        {
            order.push(preferred.to_owned());
        }
        order.extend(
            candidates
                .iter()
                .filter(|tag| preferred_tag != Some(tag.as_str()))
                .cloned(),
        );
        let mut last_error = String::new();
        for tag in order {
            match proxy_runtime::http_endpoint(&value, &tag) {
                Ok(endpoint) => return Ok((tag, endpoint)),
                Err(error) => last_error = error.message,
            }
        }
        Err(format!(
            "当前 HTTP/Mixed 入站不能用于系统代理：{last_error}"
        ))
    }
    #[cfg(test)]
    pub(in crate::app) fn pac_endpoint(
        &mut self,
    ) -> std::result::Result<std::net::SocketAddr, String> {
        let preferred = self.http_tag.clone();
        let (tag, endpoint) = self.pac_endpoint_in(&self.editor, Some(&preferred))?;
        self.http_tag = tag;
        Ok(endpoint)
    }
    pub(in crate::app) fn compiled_pac_draft_for(
        &mut self,
        profile_id: &str,
        config_json: &str,
        preferred_http_tag: Option<&str>,
    ) -> PacDraft {
        let mut draft = self.pac_draft_for(profile_id);
        if draft.mode == proxy_model::PacMode::Custom && !draft.script.trim().is_empty() {
            return draft;
        }
        let Ok((_, endpoint)) = self.pac_endpoint_in(config_json, preferred_http_tag) else {
            return draft;
        };
        let geo = self.refresh_geodata_cache_for(config_json);
        let config_value = serde_json::from_str::<serde_json::Value>(config_json)
            .unwrap_or_else(|_| serde_json::json!({}));
        if let Ok(generated) = proxy_pac::compile_draft(
            &config_value,
            endpoint,
            &draft,
            geo.as_ref().map(|c| &c.data),
        ) && draft.script != generated.script
        {
            draft.script = generated.script;
            self.save_pac_draft_for(profile_id, draft.clone());
        }
        draft
    }
    pub(in crate::app) fn save_pac_draft_for(&mut self, profile_id: &str, draft: PacDraft) {
        if profile_id.is_empty() {
            return;
        }
        if self.ui.workspace.pac.get(profile_id) != Some(&draft) {
            self.ui.workspace.pac.insert(profile_id.into(), draft);
            self.save_workspace();
        }
    }
    #[cfg(test)]
    pub(in crate::app) fn save_pac_draft(&mut self, draft: PacDraft) {
        let profile_id = self.profile_id.clone();
        self.save_pac_draft_for(&profile_id, draft);
    }
    pub(in crate::app) fn proxy_mode_for(&self, profile: &str) -> ProxyMode {
        self.ui
            .workspace
            .proxy_modes
            .get(profile)
            .copied()
            .unwrap_or_default()
    }
    pub(in crate::app) fn save_profile_proxy_mode(&mut self, profile: &str, mode: ProxyMode) {
        if profile.is_empty() {
            return;
        }
        if self.ui.workspace.proxy_modes.get(profile).copied() != Some(mode) {
            self.ui.workspace.proxy_modes.insert(profile.into(), mode);
            self.save_workspace();
        }
    }
    pub(in crate::app) fn note_applied_proxy(&mut self, mode: ProxyMode, pac: Option<&PacDraft>) {
        let mut changed = self.ui.workspace.last_proxy_mode != mode;
        self.ui.workspace.last_proxy_mode = mode;
        let next_pac = (mode == ProxyMode::Pac).then(|| pac.cloned()).flatten();
        if self.ui.workspace.last_pac != next_pac {
            self.ui.workspace.last_pac = next_pac;
            changed = true;
        }
        if changed {
            self.save_workspace();
        }
    }
    pub(in crate::app) fn sync_restore_state(&mut self, running: bool, clear_when_stopped: bool) {
        if !running {
            if clear_when_stopped && self.ui.workspace.last_core_running {
                self.ui.workspace.last_core_running = false;
                self.save_workspace();
            }
            return;
        }
        let mut changed = !self.ui.workspace.last_core_running;
        self.ui.workspace.last_core_running = true;
        if let Some(generation) = self.status.as_ref().and_then(|s| s.generation.as_ref()) {
            let mode = generation.proxy_mode;
            let profile_id = generation.candidate.profile_id.clone();
            if self.ui.workspace.last_proxy_mode != mode {
                self.ui.workspace.last_proxy_mode = mode;
                changed = true;
            }
            if mode == ProxyMode::Pac && self.ui.workspace.last_pac.is_none() {
                self.ui.workspace.last_pac = Some(self.pac_draft_for(&profile_id));
                changed = true;
            } else if mode != ProxyMode::Pac && self.ui.workspace.last_pac.take().is_some() {
                changed = true;
            }
        }
        if changed {
            self.save_workspace();
        }
    }
    fn maybe_restore_core(&mut self) {
        if !self.ui.settings_loaded
            || (!self.settings.restore_last_state && !self.post_update_restore_core)
            || self.ui.restore_attempted
            || self.busy
            || self.shutdown_requested
            || self.ui.uncertain.is_some()
            || self.write_blocker().is_some()
            || !self.ui.workspace.last_core_running
        {
            return;
        }
        let Some(status) = self.status.as_ref() else {
            return;
        };
        if status.core_state != "Stopped" || status.recovery_required {
            return;
        }
        let Some(generation) = status.generation.as_ref() else {
            return;
        };
        let http_inbound_tag = generation.http_inbound_tag.clone();
        let profile_id = generation.candidate.profile_id.clone();
        let mode = self.ui.workspace.last_proxy_mode;
        let (message, command) = match mode {
            ProxyMode::Direct => ("正在恢复上次 Core 运行状态…", Command::RestartCore),
            ProxyMode::Global => (
                "正在恢复上次 Core 运行与全局代理…",
                Command::SetProxyMode {
                    mode,
                    http_inbound_tag,
                    pac: None,
                },
            ),
            ProxyMode::Pac => {
                let pac = self
                    .ui
                    .workspace
                    .last_pac
                    .clone()
                    .unwrap_or_else(|| self.pac_draft_for(&profile_id));
                (
                    "正在恢复上次 Core 运行与 PAC 自动代理…",
                    Command::SetProxyMode {
                        mode,
                        http_inbound_tag,
                        pac: Some(pac),
                    },
                )
            }
        };
        self.ui.restore_attempted = true;
        self.post_update_restore_core = false;
        self.message = message.into();
        self.send_command(command, true);
    }
    pub(in crate::app) fn enqueue_write(&mut self, command: Command) {
        if !self.busy && self.ui.pending_followups.is_empty() {
            self.send(command);
        } else {
            self.ui.pending_followups.push_back(command);
        }
    }
    fn send(&mut self, command: Command) {
        self.send_command(command, false);
    }
    fn send_command(&mut self, command: Command, allow_stopped_proxy_mode: bool) {
        if matches!(command, Command::StopCore) {
            self.sync_restore_state(false, true);
        }
        if command.is_write() && self.busy {
            self.message = "请等待当前操作完成".into();
            return;
        }
        if command.is_write() {
            let safe_recovery = command.is_ssh_command()
                || command.is_probe_command()
                || matches!(
                    command,
                    Command::StopCore
                        | Command::Shutdown
                        | Command::ResolveProxyConflict
                        | Command::ResolveStartupConflict
                )
                || (matches!(command, Command::SaveSettings { .. }) && self.can_save_settings());
            let shutdown_safe = matches!(command, Command::StopCore | Command::Shutdown);
            if !self.ui.connected
                || self.ui.uncertain.is_some()
                || (!shutdown_safe && self.shutdown_requested)
                || (!safe_recovery && self.status.as_ref().is_some_and(|s| s.recovery_required))
            {
                self.message = self.write_blocker().unwrap_or("当前状态暂不能变更").into();
                return;
            }
        }
        if let Command::ApplyProfile {
            candidate_id,
            candidate_digest,
            proxy_mode,
            http_inbound_tag,
            ..
        } = &command
        {
            let matches = self.candidate_matches()
                && self
                    .candidate
                    .as_ref()
                    .is_some_and(|c| c.id == *candidate_id && c.digest == *candidate_digest)
                && *proxy_mode == self.mode
                && *http_inbound_tag == self.http_tag;
            if !matches {
                self.invalidate_candidate();
                self.message = "草稿或检查上下文已变化，请重新检查".into();
                return;
            }
        }
        if matches!(command, Command::ValidateDraft { .. })
            && (self.selected_profile != self.profile_id || self.has_draft_conflict())
        {
            self.message = "请等待读取配置，或先处理草稿冲突".into();
            return;
        }
        if !allow_stopped_proxy_mode
            && matches!(command, Command::SetProxyMode { .. })
            && !self.is_running()
        {
            self.message = "请先启动 Core，再切换系统代理接管方式。".into();
            return;
        }
        let poll = match command {
            Command::GetStatus => Some("status"),
            Command::GetLogs => Some("logs"),
            Command::ListProfileSummaries { .. } => Some("profiles"),
            Command::GetRuntimeConfig { .. } => Some("runtime"),
            Command::GetSshState => Some("ssh"),
            _ => None,
        };
        if poll.is_some() && self.pending.values().any(|p| p.poll == poll) {
            return;
        }
        if self.pending.len() >= MAX_PENDING {
            self.message = "请求队列已满，请等待当前操作完成".into();
            return;
        }
        if let Command::GetProfile { profile_id } = &command {
            self.stash_draft();
            self.selected_profile = profile_id.clone();
            self.view_epoch = self.view_epoch.wrapping_add(1);
            self.invalidate_candidate();
        }
        let context = self.context();
        let submitted_json =
            matches!(command, Command::ApplyProfile { .. }).then(|| self.editor.clone());
        let write = command.is_write();
        let operation_label = ui::command_name(&command);
        let is_auto_save = matches!(command, Command::UpdateProfile { .. });
        let auto_apply = matches!(command, Command::ValidateDraft { .. })
            && std::mem::take(&mut self.ui.pending_auto_apply);
        let settings_read = matches!(command, Command::GetSettings);
        let settings_write = matches!(command, Command::SaveSettings { .. });
        let request = Request::new(
            command,
            self.status
                .as_ref()
                .and_then(|s| s.generation.as_ref().map(|g| g.id.clone())),
        );
        let request_id = request.request_id.clone();
        match self.tx.try_send(request) {
            Ok(()) => {
                if settings_read || settings_write {
                    self.settings_epoch = self.settings_epoch.wrapping_add(1);
                }
                if settings_write {
                    self.settings_edited();
                }
                let settings_context = settings_read.then(|| self.settings_context());
                if write && !is_auto_save {
                    self.add_event(
                        "信息",
                        format!("已提交{operation_label}"),
                        request_id.clone(),
                    );
                }
                self.pending.insert(
                    request_id,
                    Pending {
                        context,
                        settings_context,
                        poll,
                        submitted_json,
                        asset_root: self.asset_root.clone(),
                        auto_apply,
                    },
                );
                if write {
                    self.busy = true;
                }
            }
            Err(error) => self.message = format!("请求未发送：{error}"),
        }
    }
    fn receive(&mut self) {
        while let Ok((command, response)) = self.rx.try_recv() {
            let Some(pending) = self.pending.remove(&response.request_id) else {
                continue;
            };
            if command.is_write() {
                self.busy = false;
            }
            if pending
                .settings_context
                .as_ref()
                .is_some_and(|context| context.epoch != self.settings_epoch)
            {
                continue;
            }
            let context_matches = match command {
                // Reading native JSON/history does not depend on the Core selection.
                Command::GetProfile { .. } | Command::ListHistory { .. } => {
                    pending.context.same_draft(&self.context())
                }
                Command::ValidateDraft { .. } | Command::StageHistory { .. } => {
                    pending.context == self.context()
                }
                _ => true,
            };
            if !context_matches {
                if matches!(command, Command::GetProfile { .. })
                    && pending.context.epoch == self.view_epoch
                {
                    // The latest load was superseded by editing. Keep the visible selection
                    // attached to the draft that was preserved, rather than a discarded load.
                    self.selected_profile = self.profile_id.clone();
                    self.message = "载入期间草稿已变化，已保留当前编辑".into();
                }
                if command.is_write() {
                    self.message = "草稿或编辑对象已变化，请重新检查当前草稿".into();
                }
                continue;
            }
            match response.result {
                Err(error) => {
                    if command.is_write()
                        && matches!(
                            error.code.as_str(),
                            "CONNECTION_LOST"
                                | "IPC_TIMEOUT"
                                | "IPC_MESSAGE_TOO_LARGE"
                                | "OPERATION_IN_PROGRESS"
                                | "OPERATION_RECOVERY_REQUIRED"
                        )
                    {
                        self.ui.uncertain = Some(ui::Uncertain {
                            request_id: response.request_id.clone(),
                            command: command.clone(),
                            json: pending.submitted_json.clone(),
                            profile: pending.context.profile.clone(),
                            assets: pending.asset_root.clone(),
                        });
                    }
                    if error.code == "CONNECTION_LOST" {
                        self.ui.connected = false;
                    }
                    if matches!(
                        command,
                        Command::TestSshHost { .. } | Command::ProbeSshHostKey { .. }
                    ) {
                        let action_label = ui::command_name(&command);
                        self.message = format!("{action_label}失败：{}", error.message);
                        self.add_event(
                            "错误",
                            format!("{action_label} · {error}"),
                            response.request_id.clone(),
                        );
                    } else {
                        self.fail_command(&command, error.clone(), response.request_id.clone());
                    }
                    if matches!(command, Command::UpdateProfile { .. })
                        && error.code == "ASSET_REVISION_CONFLICT"
                        && pending.context.profile == self.profile_id
                    {
                        self.ui.draft_conflict = true;
                        self.stash_draft();
                    }
                    if matches!(command, Command::GetProfile { .. })
                        && pending.context.epoch == self.view_epoch
                    {
                        self.selected_profile = self.profile_id.clone();
                    }
                    if matches!(command, Command::Shutdown) {
                        self.shutdown_requested = false;
                        if let Some(wakeup) = &self.wakeup {
                            wakeup.reveal();
                        }
                    }
                    if matches!(command, Command::ProbeSshHostKey { .. }) {
                        self.ui.ssh_host_form.probing = false;
                        self.ui.ssh_host_form.probe_note = None;
                        self.ui.ssh_host_form.error = Some(error.message.clone());
                    }
                    if let Command::TestSshHost { ref host_id, .. } = command {
                        if !host_id.is_empty() {
                            self.ui.ssh_host_tests.insert(
                                host_id.clone(),
                                ui::SshHostTestStatus::Error(error.message.clone()),
                            );
                        } else {
                            self.ui.ssh_host_form.testing = false;
                            self.ui.ssh_host_form.test_result =
                                Some((false, error.message.clone()));
                        }
                    }
                    self.message = format!("{} 请求：{}", self.message, response.request_id);
                    if command.is_write() {
                        self.ui.pending_followups.clear();
                        self.failed_request = Some(response.request_id);
                        if matches!(command, Command::Shutdown) {
                            self.shutdown_requested = false;
                            if self.pending_update_launch.take().is_some() {
                                self.ui.update.phase = ui::UpdatePhase::Error;
                                self.ui.update.error = Some(self.message.clone());
                            }
                        }
                        if command.is_ssh_command() {
                            self.send(Command::GetSshState);
                        } else {
                            self.send(Command::GetStatus);
                        }
                    }
                    if matches!(command, Command::GetStatus) {
                        self.ui.connected = false;
                    }
                }
                Ok(value) => {
                    let was_write = command.is_write();
                    match command {
                        Command::GetStatus => {
                            if let Ok(status) = serde_json::from_value::<Status>(value) {
                                let old_identity = self.status.as_ref().map(|s| {
                                    (&s.supervisor_epoch, s.generation.as_ref().map(|g| &g.id))
                                });
                                let new_identity = Some((
                                    &status.supervisor_epoch,
                                    status.generation.as_ref().map(|g| &g.id),
                                ));
                                if old_identity != new_identity {
                                    self.invalidate_candidate();
                                    self.ui.route_tested = None;
                                    self.route_result.clear();
                                }
                                self.connection_restored();
                                if !self.ui.settings_loaded
                                    && !self.pending.values().any(|p| p.settings_context.is_some())
                                {
                                    self.send(Command::GetSettings);
                                }
                                if !self.ui.profiles_loaded
                                    && !self.pending.values().any(|p| p.poll == Some("profiles"))
                                {
                                    self.refresh_profiles();
                                }
                                if !self.ui.ssh_loaded
                                    && !self.pending.values().any(|p| p.poll == Some("ssh"))
                                {
                                    self.send(Command::GetSshState);
                                }
                                let generation = status.generation.as_ref().map(|g| g.id.clone());
                                let running = status.core_state == "Running";
                                if let Some(avail) = &status.proxy_availability {
                                    if !self.ui.probe_config_dirty {
                                        self.ui.probe_config_draft = avail.config.clone();
                                    }
                                    if !self.ui.probe_config_loaded {
                                        self.ui.probe_adhoc_url = avail.config.target_url.clone();
                                        self.ui.probe_config_loaded = true;
                                    }
                                }
                                self.status = Some(status);
                                self.sync_restore_state(running, false);
                                self.maybe_restore_core();
                                if let Some(generation_id) = generation {
                                    if self
                                        .ui
                                        .runtime
                                        .as_ref()
                                        .is_none_or(|r| r.generation_id != generation_id)
                                    {
                                        self.send(Command::GetRuntimeConfig { generation_id });
                                    }
                                } else {
                                    self.ui.runtime = None;
                                }
                            }
                        }
                        Command::GetRuntimeConfig { generation_id } => {
                            if self
                                .status
                                .as_ref()
                                .and_then(|s| s.generation.as_ref())
                                .is_some_and(|g| g.id == generation_id)
                                && let Ok(config) = serde_json::from_value::<RuntimeConfig>(value)
                                && config.generation_id == generation_id
                            {
                                self.ui.runtime = Some(config);
                            }
                        }
                        Command::ListProfileSummaries { after, .. } => {
                            if let Ok(page) = serde_json::from_value::<ProfilePage>(value) {
                                if after.is_none() {
                                    self.profiles.clear();
                                }
                                self.profiles.extend(page.items);
                                self.ui.profiles_loaded = page.next_after.is_none();
                                if after.is_none()
                                    && self.profile_id.is_empty()
                                    && self.selected_profile.is_empty()
                                    && let Some(p) = self.profiles.first()
                                {
                                    self.send(Command::GetProfile {
                                        profile_id: p.id.clone(),
                                    });
                                }
                                if let Some(after) = page.next_after {
                                    self.send(Command::ListProfileSummaries {
                                        after: Some(after),
                                        limit: 100,
                                    });
                                }
                            }
                        }
                        Command::GetProfile { .. } => {
                            if let Ok(p) = serde_json::from_value(value) {
                                self.load(p);
                            }
                        }
                        Command::ListHistory { .. } => {
                            self.history = serde_json::from_value(value).unwrap_or_default()
                        }
                        Command::StageHistory { .. } => {
                            if let Some(json) = value.get("json").and_then(|v| v.as_str()) {
                                let core = value
                                    .pointer("/candidate/core/version")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("历史版本")
                                    .to_owned();
                                self.open_history_diff(ui::HistoryPreview {
                                    json: json.into(),
                                    core,
                                });
                                self.message =
                                    "已准备历史与当前草稿的比较；确认后才会替换草稿。".into();
                            }
                        }
                        Command::GetSettings => {
                            if let Ok(s) = serde_json::from_value::<Settings>(value) {
                                // A read updates the saved baseline even when editing superseded it.
                                // Completing initial loading prevents status polling from retrying forever.
                                let can_replace_draft = !self.ui.settings_dirty
                                    && pending.settings_context.as_ref()
                                        == Some(&self.settings_context());
                                self.ui.saved_settings = Some(s.clone());
                                self.ui.settings_loaded = true;
                                if can_replace_draft {
                                    let raw_core = s.core_path.to_string_lossy().into_owned();
                                    self.core_path = to_portable_string(&self.root, &raw_core);
                                    let remembered_assets = self
                                        .ui
                                        .workspace
                                        .asset_roots
                                        .get(&self.core_path)
                                        .or_else(|| self.ui.workspace.asset_roots.get(&raw_core))
                                        .cloned();
                                    self.asset_root = remembered_assets
                                        .map(|value| to_portable_string(&self.root, &value))
                                        .unwrap_or_else(|| {
                                            let fallback = s
                                                .core_path
                                                .parent()
                                                .filter(|p| !p.as_os_str().is_empty())
                                                .map(|p| p.to_string_lossy().into_owned())
                                                .unwrap_or_else(|| ".".into());
                                            to_portable_string(&self.root, &fallback)
                                        });
                                    self.settings = s;
                                }
                                self.maybe_restore_core();

                                self.start_dependencies("Status", "", None);
                            }
                        }
                        Command::ValidateDraft { .. } => {
                            if let Ok(c) = serde_json::from_value::<Candidate>(value) {
                                self.message = format!("Core 配置校验通过：{}", c.core.version);
                                self.accept_candidate_with_mode(c, pending.auto_apply);
                            }
                        }
                        Command::GetOperation { request_id } => {
                            self.resolve_operation(&request_id, value);
                        }
                        Command::DeleteProfile { profile_id, .. } => {
                            self.profile_deleted(&profile_id)
                        }
                        Command::GetLogs => {
                            self.logs = serde_json::from_value(value).unwrap_or_default()
                        }
                        Command::TestRoute { .. } => {
                            self.route_result =
                                serde_json::to_string_pretty(&value).unwrap_or_default()
                        }
                        Command::TestPac { .. } => {
                            self.ui.pac_test =
                                serde_json::to_string_pretty(&value).unwrap_or_default();
                            self.message = "PAC 执行测试完成。".into();
                        }
                        Command::TestLatency { .. } => {
                            self.ui.latency_result =
                                serde_json::to_string_pretty(&value).unwrap_or_default();
                            self.message = "TCP 延迟探测完成。".into();
                        }
                        Command::ProbeSshHostKey { .. } => {
                            self.ui.ssh_host_form.probing = false;
                            if let Ok(probe) = serde_json::from_value::<SshHostKeyProbe>(value) {
                                self.ui.ssh_host_form.host_key_fingerprint =
                                    probe.fingerprint.clone();
                                self.ui.ssh_host_form.error = None;
                                self.ui.ssh_host_form.probe_note = Some(format!(
                                    "已获取服务器指纹（{}）：{}",
                                    probe.algorithm, probe.fingerprint
                                ));
                                self.message = "已探测 SSH 服务器 Host Key 指纹。".into();
                            }
                        }
                        Command::TestSshHost { ref host_id, .. } => {
                            if let Ok(res) = serde_json::from_value::<SshHostTestResult>(value) {
                                let msg = format!(
                                    "握手与身份校验通过（账号 {}，RTT {} ms）",
                                    res.username, res.latency_ms
                                );
                                if !host_id.is_empty() {
                                    self.ui.ssh_host_tests.insert(
                                        host_id.clone(),
                                        ui::SshHostTestStatus::Ok(msg.clone()),
                                    );
                                } else {
                                    self.ui.ssh_host_form.testing = false;
                                    self.ui.ssh_host_form.test_result = Some((true, msg.clone()));
                                }
                                self.message = format!("跳板机「{}:{}」{msg}", res.host, res.port);
                                self.add_event("信息", self.message.clone(), response.request_id);
                            }
                        }
                        Command::GetSshState => {
                            if let Ok(state) = serde_json::from_value::<SshState>(value) {
                                self.ui.ssh_state = state;
                                self.ui.ssh_loaded = true;
                            }
                        }
                        Command::SaveSshCredential { ref credential } => {
                            if let Ok(state) = serde_json::from_value::<SshState>(value) {
                                let target_name = credential.name.trim().to_owned();
                                let target_user = credential.username.trim().to_owned();
                                let matched_id = if !credential.id.is_empty() {
                                    Some(credential.id.clone())
                                } else {
                                    state
                                        .credentials
                                        .iter()
                                        .rev()
                                        .find(|c| {
                                            c.name == target_name && c.username == target_user
                                        })
                                        .map(|c| c.id.clone())
                                };
                                self.ui.ssh_state = state;
                                self.ui.ssh_loaded = true;
                                if self.ui.ssh_cred_form.return_to_host {
                                    self.ui.ssh_cred_form.return_to_host = false;
                                    if let Some(cid) = matched_id {
                                        self.ui.ssh_host_form.cred_mode =
                                            ui::SshHostCredMode::Reuse;
                                        self.ui.ssh_host_form.credential_id = cid;
                                    }
                                    self.ui.dialog = Some(ui::Dialog::SshHost);
                                }
                                self.clear_request_failure();
                                self.message = "已保存 SSH 凭证。".into();
                                self.add_event("信息", "已保存 SSH 凭证", response.request_id);
                            }
                        }
                        Command::SaveSshHost { ref host, .. } => {
                            if let Ok(state) = serde_json::from_value::<SshState>(value) {
                                let target_name = host.name.trim().to_owned();
                                let target_addr = host.host.trim().to_owned();
                                let matched_id = if !host.id.is_empty() {
                                    Some(host.id.clone())
                                } else {
                                    state
                                        .hosts
                                        .iter()
                                        .rev()
                                        .find(|h| h.name == target_name && h.host == target_addr)
                                        .map(|h| h.id.clone())
                                };
                                if let Some(ref hid) = matched_id {
                                    self.ui.ssh_host_tests.remove(hid);
                                }
                                self.ui.ssh_state = state;
                                self.ui.ssh_loaded = true;
                                if self.ui.ssh_host_form.return_to_pf {
                                    self.ui.ssh_host_form.return_to_pf = false;
                                    if let Some(hid) = matched_id {
                                        self.ui.pf_form.outbound_is_ssh = true;
                                        self.ui.pf_form.ssh_host_id = hid;
                                        self.ui.pf_form.network = "tcp".into();
                                        self.ui.pf_form.parsed_ssh_hint = None;
                                    }
                                    self.ui.dialog = Some(ui::Dialog::PortForward);
                                }
                                self.clear_request_failure();
                                self.message = "已保存 SSH 跳板机。".into();
                                self.add_event("信息", "已保存 SSH 跳板机", response.request_id);
                            }
                        }
                        Command::SaveSshForward { start_now, .. } => {
                            if let Ok(state) = serde_json::from_value::<SshState>(value) {
                                self.ui.ssh_state = state;
                                self.ui.ssh_loaded = true;
                                self.clear_request_failure();
                                let msg = if start_now {
                                    "SSH 隧道已保存并启动。"
                                } else {
                                    "已保存 SSH 端口转发。"
                                };
                                self.message = msg.into();
                                self.add_event("信息", msg, response.request_id);
                            }
                        }
                        Command::StartAllSshForwards => {
                            if let Ok(state) = serde_json::from_value::<SshState>(value) {
                                let running = state
                                    .runtime
                                    .iter()
                                    .filter(|r| r.state == SshForwardState::Running)
                                    .count();
                                let err_count = state
                                    .runtime
                                    .iter()
                                    .filter(|r| r.state == SshForwardState::Error)
                                    .count();
                                self.ui.ssh_state = state;
                                self.ui.ssh_loaded = true;
                                self.clear_request_failure();
                                self.message = if err_count > 0 {
                                    format!(
                                        "批量启动完成：运行中 {running} 条，{err_count} 条启动失败"
                                    )
                                } else {
                                    format!("已启动全部 SSH 隧道（运行中 {running} 条）")
                                };
                                self.add_event("信息", self.message.clone(), response.request_id);
                            }
                        }
                        Command::StopAllSshForwards => {
                            if let Ok(state) = serde_json::from_value::<SshState>(value) {
                                self.ui.ssh_state = state;
                                self.ui.ssh_loaded = true;
                                self.clear_request_failure();
                                self.message = "已停止全部 SSH 隧道。".into();
                                self.add_event("信息", "已停止全部 SSH 隧道", response.request_id);
                            }
                        }
                        Command::CheckProxyAvailability { .. } => {
                            if let Ok(avail) = serde_json::from_value::<ProxyAvailability>(value) {
                                let badge = avail.badge_text.clone();
                                if let Some(status) = self.status.as_mut() {
                                    status.proxy_availability = Some(avail);
                                }
                                self.message = if badge == "检测中…" {
                                    "正在检测代理可用性…".into()
                                } else {
                                    format!("代理可用性：{badge}")
                                };
                            }
                        }
                        Command::SaveProxyProbeConfig { .. } => {
                            if let Ok(avail) = serde_json::from_value::<ProxyAvailability>(value) {
                                self.ui.probe_config_draft = avail.config.clone();
                                self.ui.probe_adhoc_url = avail.config.target_url.clone();
                                self.ui.probe_config_dirty = false;
                                self.ui.probe_config_loaded = true;
                                if let Some(status) = self.status.as_mut() {
                                    status.proxy_availability = Some(avail);
                                }
                                self.clear_request_failure();
                                self.message =
                                    "已保存代理探测设置（热生效，无需重启 Core）。".into();
                                self.add_event("信息", "已保存代理探测设置", response.request_id);
                            }
                        }
                        Command::DeleteSshCredential { .. }
                        | Command::DeleteSshHost { .. }
                        | Command::DeleteSshForward { .. }
                        | Command::StartSshForward { .. }
                        | Command::StopSshForward { .. } => {
                            if let Ok(state) = serde_json::from_value::<SshState>(value) {
                                self.ui.ssh_state = state;
                                self.ui.ssh_loaded = true;
                                self.clear_request_failure();
                                let label = ui::command_name(&command);
                                self.message = format!("{label}已完成。");
                                self.add_event(
                                    "信息",
                                    format!("{label}已完成"),
                                    response.request_id,
                                );
                            }
                        }
                        Command::TestRunningRoute {
                            generation_id,
                            context,
                        } => {
                            if self
                                .status
                                .as_ref()
                                .and_then(|s| s.generation.as_ref())
                                .is_some_and(|g| g.id == generation_id)
                            {
                                self.ui.route_tested = Some((generation_id, context));
                                self.route_result =
                                    serde_json::to_string_pretty(&value).unwrap_or_default();
                            }
                        }
                        Command::Shutdown => {
                            self.shutdown_requested = false;
                            if let Some((runner_exe, plan_path)) = self.pending_update_launch.take()
                            {
                                match crate::updater::spawn_detached_updater(
                                    &runner_exe,
                                    &plan_path,
                                ) {
                                    Ok(()) => {
                                        self.exit = true;
                                    }
                                    Err(error) => {
                                        let msg = format!("无法启动更新程序：{error}");
                                        self.ui.update.phase = ui::UpdatePhase::Error;
                                        self.ui.update.error = Some(msg.clone());
                                        self.message = msg;
                                    }
                                }
                            } else {
                                self.request_exit(ui::ExitKind::Gui);
                            }
                        }
                        Command::CreateProfile { .. } => {
                            if let Ok(profile) = serde_json::from_value(value) {
                                self.imported_profile(profile);
                            }
                            self.refresh_profiles();
                        }
                        Command::UpdateProfile { .. } => {
                            if let Ok(profile) = serde_json::from_value::<Profile>(value) {
                                self.profile_updated(profile);
                                self.clear_request_failure();
                                self.refresh_profiles();
                            }
                        }
                        Command::ApplyProfile {
                            proxy_mode, pac, ..
                        } => {
                            self.applied_draft(
                                &pending.context.profile,
                                pending.submitted_json.as_deref(),
                            );
                            self.save_profile_proxy_mode(&pending.context.profile, proxy_mode);
                            self.note_applied_proxy(proxy_mode, pac.as_ref());
                            self.clear_request_failure();
                            self.ui.onboarding = false;
                            self.add_event("信息", "配置已应用", response.request_id.clone());
                            self.message = "配置已应用，正在读取最新运行状态。".into();
                            self.invalidate_candidate();
                            self.send(Command::GetStatus);
                            self.refresh_profiles();
                            if self.selected_profile == pending.context.profile {
                                self.send(Command::GetProfile {
                                    profile_id: self.profile_id.clone(),
                                });
                            }
                        }
                        Command::SaveSettings { settings } => {
                            self.accept_saved_settings(settings, pending.asset_root);
                            self.message = "设置已保存；运行中的 Core 保持原版本。".into();
                            self.add_event("信息", "设置已保存", response.request_id);
                            self.send(Command::GetStatus);
                        }
                        Command::ResolveProxyConflict => {
                            self.clear_request_failure();
                            self.message =
                                "已保留当前系统代理设置并解除冲突，可重新检查或启动 Core。".into();
                            self.add_event(
                                "信息",
                                "已保留外部系统代理并解除租约冲突",
                                response.request_id,
                            );
                            self.send(Command::GetStatus);
                        }
                        Command::ResolveStartupConflict => {
                            self.clear_request_failure();
                            self.message = "已重新接管登录自启计划任务，可继续保存设置。".into();
                            self.add_event("信息", "已重置登录自启任务冲突", response.request_id);
                            self.send(Command::GetStatus);
                            self.send(Command::GetSettings);
                        }
                        Command::StopCore | Command::RestartCore => {
                            self.clear_request_failure();
                            let label = ui::command_name(&command);
                            self.message = format!("{label}已完成，正在刷新状态。");
                            self.add_event("信息", format!("{label}已完成"), response.request_id);
                            self.send(Command::GetStatus);
                        }
                        Command::SetProxyMode { mode, ref pac, .. } => {
                            if let Some(running_profile) = self.committed_id().map(str::to_owned) {
                                self.save_profile_proxy_mode(&running_profile, mode);
                                if self.profile_id == running_profile {
                                    self.mode = mode;
                                }
                            }
                            self.note_applied_proxy(mode, pac.as_ref());
                            self.clear_request_failure();
                            let label = ui::command_name(&command);
                            self.message = format!("{label}已完成，正在刷新状态。");
                            self.add_event("信息", format!("{label}已完成"), response.request_id);
                            self.send(Command::GetStatus);
                        }
                        _ => {
                            self.message = "操作已完成，正在刷新状态".into();
                            self.send(Command::GetStatus);
                        }
                    }
                    if was_write
                        && !self.busy
                        && let Some(next) = self.ui.pending_followups.pop_front()
                    {
                        self.send(next);
                    }
                }
            }
        }
    }
    fn load(&mut self, p: Profile) {
        self.stash_draft();
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.ui.guided = Default::default();
        self.ui.inline_rename = None;
        self.ui.node_share_open = false;
        self.ui.node_share_input.clear();
        self.ui.node_share_feedback = None;
        self.selected_profile = p.id.clone();
        self.profile_id = p.id;
        self.saved_json = p.json.clone();
        self.editor = p.json;
        self.revision = p.revision;
        self.restore_draft();
        self.mode = self.proxy_mode_for(&self.profile_id);
        self.sync_http_tag();
        self.reset_undo(&self.editor.clone());
        self.ui.pac_notes.clear();
        self.ui.pac_test.clear();
        self.ui.pac_checked = false;
        self.ui.pac_domain_filter.clear();
        self.ui.pac_domain_kind_filter = Default::default();
        self.ui.pac_selected_domains.clear();
        self.ui.pac_batch_report = None;
        self.ui.pac_compile_key = None;
        self.ui.pac_compile_stats = Default::default();
        self.ui.allow_dynamic = false;
        self.invalidate_candidate();
        self.history.clear();
        self.send(Command::ListHistory {
            profile_id: self.profile_id.clone(),
        });
    }
    fn start_dependencies(
        &mut self,
        action: &'static str,
        install_id: &str,
        repaint: Option<egui::Context>,
    ) {
        if !cfg!(windows) || self.dependency_job.is_some() {
            return;
        }
        let Some(repaint) = repaint.or_else(|| self.dependency_repaint.clone()) else {
            return;
        };
        let select = action != "Status" || self.core_path.is_empty();
        let response = crate::dependencies::spawn(
            crate::dependencies::Job::new(action, &self.root, &self.dependency_version, install_id),
            repaint,
        );
        self.dependency_job = Some(DependencyJob {
            response,
            context: self.settings_context(),
            asset_root: self.asset_root.clone(),
            select,
            version: self.dependency_version.clone(),
        });
        self.dependency_message = String::new();
    }
    fn receive_dependencies(&mut self) {
        let Some(job) = &self.dependency_job else {
            return;
        };
        let result = match job.response.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(Error::new(
                "DEPENDENCY_INSTALL_FAILED",
                "Dependency worker disconnected",
            )),
        };
        let job = self.dependency_job.take().unwrap();
        match result {
            Ok(report) => {
                let matches = job.context == self.settings_context()
                    && job.asset_root == self.asset_root
                    && job.version == self.dependency_version;
                if let Some(bundle) = &report.selected {
                    if job.select && matches {
                        self.core_path =
                            to_portable_string(&self.root, &bundle.core_path.to_string_lossy());
                        self.asset_root =
                            to_portable_string(&self.root, &bundle.asset_root.to_string_lossy());
                        self.settings_edited();
                        self.invalidate_candidate();
                        self.dependency_message = format!(
                            "{} 已验证并选用。请保存设置，再检查并应用配置。",
                            bundle.version
                        );
                    } else {
                        self.dependency_message = format!(
                            "{} 已验证，已保留期间的新设置。需要时可选用该版本。",
                            bundle.version
                        );
                    }
                } else {
                    self.dependency_message =
                        "当前没有已验证的受管版本，请下载安装官方依赖或手动选择已有 Core。".into();
                }
                self.dependency_report = report;
            }
            Err(error) => self.dependency_message = error.to_string(),
        }
    }
    /// Uncloaks (if still in background startup), reveals, and focuses the main viewport.
    pub(super) fn reveal_window(&mut self, ctx: &egui::Context) {
        self.ui.background_hide = ui::BackgroundHide::None;
        if let Some(wakeup) = &self.wakeup {
            wakeup.set_cloaked(false);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    /// Completes the `--background` hide-after-frame-1 sequence without flashing on Windows.
    pub(super) fn advance_background_hide(&mut self, ctx: &egui::Context) {
        match self.ui.background_hide {
            ui::BackgroundHide::None => {}
            ui::BackgroundHide::HideAfterFirstFrame => {
                if ctx.cumulative_pass_nr() == 0 {
                    ctx.request_repaint();
                } else {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    self.ui.background_hide = ui::BackgroundHide::UncloakAfterHide;
                    if let Some(wakeup) = &self.wakeup {
                        wakeup.request();
                    } else {
                        ctx.request_repaint();
                    }
                }
            }
            ui::BackgroundHide::UncloakAfterHide => {
                if let Some(wakeup) = &self.wakeup {
                    wakeup.set_cloaked(false);
                }
                self.ui.background_hide = ui::BackgroundHide::None;
            }
        }
    }

    #[cfg(any(windows, test))]
    fn tray_action(&mut self, action: &str, ctx: &egui::Context) {
        if let Some(profile) = action.strip_prefix("profile:") {
            self.open_profile_from_tray(profile, ctx);
            return;
        }
        match action {
            "open" => self.reveal_window(ctx),
            "exit" => {
                if !self.shutdown_requested {
                    self.reveal_window(ctx);
                    self.open_exit_dialog();
                }
            }
            "exit-gui" => {
                if !self.busy && !self.shutdown_requested && self.ui.uncertain.is_none() {
                    self.request_exit(ui::ExitKind::Gui);
                }
            }
            "quit" => {
                self.request_exit(ui::ExitKind::Shutdown);
                if !self.ui.connected || self.ui.uncertain.is_some() {
                    self.reveal_window(ctx);
                }
            }
            _ if self.shutdown_requested => {}
            "stop" => self.send(Command::StopCore),
            "start" => {
                if self.committed_id().is_some() {
                    self.send(Command::RestartCore);
                } else {
                    self.ui.page = Page::Profiles;
                    self.reveal_window(ctx);
                }
            }
            "direct" => self.send(Command::SetProxyMode {
                mode: ProxyMode::Direct,
                http_inbound_tag: self.runtime_http_tag(),
                pac: None,
            }),
            "global" => self.send(Command::SetProxyMode {
                mode: ProxyMode::Global,
                http_inbound_tag: self.runtime_http_tag(),
                pac: None,
            }),
            "pac" => {
                let http_inbound_tag = self.runtime_http_tag();
                let (profile_id, config_json) = self.active_pac_target();
                let pac = self.compiled_pac_draft_for(
                    &profile_id,
                    &config_json,
                    Some(http_inbound_tag.as_str()),
                );
                self.send(Command::SetProxyMode {
                    mode: ProxyMode::Pac,
                    http_inbound_tag,
                    pac: Some(pac),
                });
            }
            _ => {}
        }
    }
    fn advance_shutdown(&mut self) {
        if self.shutdown_requested
            && !self.busy
            && !self.exit
            && self.ui.connected
            && self.ui.uncertain.is_none()
            && self.drafts_ready_for_exit(ui::ExitKind::Shutdown)
        {
            self.send(Command::Shutdown);
        }
    }
    fn load_post_update_feedback(&mut self) {
        let last_result = crate::updater::take_last_update_result(&self.root);
        let post_state = crate::updater::take_post_update_state(&self.root);
        crate::updater::cleanup_update_artifacts(&self.root);
        let mut restore_state = None;
        match last_result {
            Some(crate::updater::UpdateResult::Succeeded {
                from_version,
                to_version,
            }) => {
                if self.ui.workspace.update_skipped_version.as_deref() == Some(to_version.as_str())
                {
                    self.ui.workspace.update_skipped_version = None;
                    self.save_workspace();
                }
                let msg = format!("已成功从 v{from_version} 更新到 v{to_version}。");
                self.ui.update.last_result_banner = Some((true, msg.clone()));
                self.message = msg;
                restore_state = post_state;
            }
            Some(crate::updater::UpdateResult::Failed {
                from_version,
                to_version,
                error,
                rolled_back,
            }) => {
                let msg = if rolled_back {
                    format!("未能更新到 v{to_version}（{error}），已自动回滚到 v{from_version}。")
                } else {
                    format!("未能完成向 v{to_version} 的更新：{error}")
                };
                self.ui.update.last_result_banner = Some((false, msg.clone()));
                self.message = msg;
                restore_state = post_state;
            }
            None => {}
        }
        if let Some(post_state) = restore_state {
            if post_state.restore_core_running {
                self.post_update_restore_core = true;
                self.ui.workspace.last_core_running = true;
                self.ui.workspace.last_proxy_mode = post_state.restore_proxy_mode;
                if let Some(pac) = post_state.restore_pac {
                    self.ui.workspace.last_pac = Some(pac);
                }
            }
            self.post_update_resume_ssh = post_state.resume_ssh_forwards;
        }
    }
    fn maybe_resume_post_update_ssh(&mut self) {
        if self.post_update_resume_ssh.is_empty()
            || !self.ui.connected
            || !self.ui.ssh_loaded
            || self.busy
            || self.shutdown_requested
            || self.ui.uncertain.is_some()
            || self.write_blocker().is_some()
        {
            return;
        }
        let ids = std::mem::take(&mut self.post_update_resume_ssh);
        for id in ids {
            if self.ui.ssh_state.forwards.iter().any(|f| f.id == id)
                && !self.ui.ssh_state.runtime.iter().any(|r| {
                    r.forward_id == id
                        && matches!(
                            r.state,
                            SshForwardState::Running | SshForwardState::Connecting
                        )
                })
            {
                self.enqueue_write(Command::StartSshForward { id });
            }
        }
    }
    fn local_http_proxy_addr(&self) -> Option<std::net::SocketAddr> {
        let status = self.status.as_ref()?;
        if status.core_state != "Running" {
            return None;
        }
        let generation = status.generation.as_ref()?;
        let runtime_json = self
            .ui
            .runtime
            .as_ref()
            .filter(|r| r.generation_id == generation.id)
            .map(|r| r.json.clone())
            .unwrap_or_else(|| self.active_pac_target().1);
        self.pac_endpoint_in(&runtime_json, Some(generation.http_inbound_tag.as_str()))
            .ok()
            .map(|(_, addr)| addr)
    }
    fn maybe_auto_check_updates(&mut self, ctx: &egui::Context) {
        let now_inst = Instant::now();
        if !self.auto_update_enabled
            || !self.ui.workspace.update_auto_check
            || self.update_rx.is_some()
            || !matches!(
                self.ui.update.phase,
                ui::UpdatePhase::Idle | ui::UpdatePhase::UpToDate
            )
            || now_inst < self.next_auto_check_at
            || (self.startup_background && !self.ui.connected)
        {
            return;
        }
        let now = crate::updater::current_unix_secs();
        if crate::updater::is_update_check_due(self.ui.workspace.update_last_checked_utc, now) {
            self.next_auto_check_at =
                now_inst + Duration::from_secs(crate::updater::AUTO_CHECK_INTERVAL_SECS);
            self.start_update_check(Some(ctx.clone()), false);
        } else if let Some(prev) = self.ui.workspace.update_last_checked_utc {
            let remaining = crate::updater::AUTO_CHECK_INTERVAL_SECS
                .saturating_sub(now.saturating_sub(prev))
                .max(60);
            self.next_auto_check_at = now_inst + Duration::from_secs(remaining);
        }
    }
    pub(in crate::app) fn start_update_check(
        &mut self,
        repaint: Option<egui::Context>,
        manual: bool,
    ) {
        if matches!(
            self.ui.update.phase,
            ui::UpdatePhase::Checking | ui::UpdatePhase::Downloading
        ) {
            return;
        }
        self.update_check_manual = manual;
        self.ui.update.phase = ui::UpdatePhase::Checking;
        self.ui.update.error = None;
        if manual {
            self.ui.update.staged = None;
            self.ui.update.downloaded_bytes = 0;
            self.ui.update.total_bytes = None;
            self.message = "正在检查 Proxy Pilot 更新…".into();
        }
        self.update_rx = Some(crate::updater::spawn_check(
            self.ui.workspace.update_channel,
            self.local_http_proxy_addr(),
            repaint,
        ));
    }
    pub(in crate::app) fn start_update_download(&mut self, repaint: Option<egui::Context>) {
        if matches!(
            self.ui.update.phase,
            ui::UpdatePhase::Checking | ui::UpdatePhase::Downloading
        ) {
            return;
        }
        let Some(info) = self.ui.update.available.clone() else {
            return;
        };
        if let Ok(exe) = std::env::current_exe()
            && let Some(install_dir) = exe.parent()
            && let Err(error) = crate::updater::probe_install_dir_writable(install_dir)
        {
            self.ui.update.phase = ui::UpdatePhase::Error;
            self.ui.update.error = Some(error.clone());
            self.message = error;
            return;
        }
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.update_cancel = Some(cancel.clone());
        self.ui.update.phase = ui::UpdatePhase::Downloading;
        self.ui.update.downloaded_bytes = 0;
        self.ui.update.total_bytes = Some(info.asset_size).filter(|&s| s > 0);
        self.ui.update.staged = None;
        self.ui.update.error = None;
        self.message = format!("正在下载 Proxy Pilot v{}…", info.version);
        self.update_rx = Some(crate::updater::spawn_download_and_stage(
            self.root.clone(),
            info,
            self.local_http_proxy_addr(),
            cancel,
            repaint,
        ));
    }
    pub(in crate::app) fn cancel_update_download(&mut self) {
        if let Some(cancel) = self.update_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.update_rx = None;
        self.ui.update.phase = if self.ui.update.available.is_some() {
            ui::UpdatePhase::Available
        } else {
            ui::UpdatePhase::Idle
        };
        self.ui.update.downloaded_bytes = 0;
        self.ui.update.total_bytes = None;
        self.ui.update.error = None;
        self.message = "已取消更新下载。".into();
    }
    pub(in crate::app) fn skip_update_version(&mut self, version: &str) {
        self.ui.workspace.update_skipped_version = Some(version.to_owned());
        self.save_workspace();
        self.ui.update.latest_checked = Some(version.to_owned());
        self.ui.update.available = None;
        self.ui.update.staged = None;
        self.ui.update.phase = ui::UpdatePhase::UpToDate;
        self.ui.update.error = None;
        if matches!(self.ui.dialog, Some(ui::Dialog::AppUpdate)) {
            self.ui.dialog = None;
        }
        self.message = format!("已跳过 v{version}，后续自动检查将不再提示该版本。");
    }
    pub(in crate::app) fn begin_restart_to_update(&mut self) {
        if self.busy || self.shutdown_requested || self.ui.uncertain.is_some() {
            self.message = "当前有后台操作正在进行，请稍候再重启更新。".into();
            return;
        }
        let Some(staged) = self.ui.update.staged.clone() else {
            return;
        };
        if !self.drafts_ready_for_exit(ui::ExitKind::Shutdown) {
            self.message = "存在未保存草稿，请先保存、导出或放弃后再重新点击更新。".into();
            return;
        }
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(error) => {
                let msg = format!("无法定位当前程序路径：{error}");
                self.ui.update.phase = ui::UpdatePhase::Error;
                self.ui.update.error = Some(msg.clone());
                self.message = msg;
                return;
            }
        };
        let Some(install_dir) = exe.parent() else {
            let msg = "无法确定当前程序安装目录。".to_owned();
            self.ui.update.phase = ui::UpdatePhase::Error;
            self.ui.update.error = Some(msg.clone());
            self.message = msg;
            return;
        };
        if let Err(error) = crate::updater::probe_install_dir_writable(install_dir) {
            self.ui.update.phase = ui::UpdatePhase::Error;
            self.ui.update.error = Some(error.clone());
            self.message = error;
            return;
        }
        let resume_ssh_forwards = self
            .ui
            .ssh_state
            .runtime
            .iter()
            .filter(|r| {
                matches!(
                    r.state,
                    SshForwardState::Running | SshForwardState::Connecting
                )
            })
            .map(|r| r.forward_id.clone())
            .collect();
        let post_state = crate::updater::PostUpdateState {
            from_version: env!("CARGO_PKG_VERSION").to_owned(),
            to_version: staged.info.version.clone(),
            restore_core_running: self.is_running(),
            restore_proxy_mode: self
                .status
                .as_ref()
                .and_then(|s| s.generation.as_ref())
                .map(|g| g.proxy_mode)
                .unwrap_or(self.ui.workspace.last_proxy_mode),
            restore_pac: self.ui.workspace.last_pac.clone(),
            resume_ssh_forwards,
        };
        if let Err(error) = crate::updater::save_post_update_state(&self.root, &post_state) {
            self.ui.update.phase = ui::UpdatePhase::Error;
            self.ui.update.error = Some(error.clone());
            self.message = error;
            return;
        }
        let (runner_exe, plan_path) = match crate::updater::prepare_update_launch(
            install_dir,
            &self.root,
            &staged,
            env!("CARGO_PKG_VERSION"),
            false,
        ) {
            Ok(paths) => paths,
            Err(error) => {
                self.ui.update.phase = ui::UpdatePhase::Error;
                self.ui.update.error = Some(error.clone());
                self.message = error;
                return;
            }
        };
        self.ui.dialog = None;
        if self.ui.connected {
            self.pending_update_launch = Some((runner_exe, plan_path));
            self.message = "正在关闭后台服务并准备应用更新…".into();
            self.request_exit(ui::ExitKind::Shutdown);
        } else {
            match crate::updater::spawn_detached_updater(&runner_exe, &plan_path) {
                Ok(()) => {
                    self.exit = true;
                }
                Err(error) => {
                    let msg = format!("无法启动更新程序：{error}");
                    self.ui.update.phase = ui::UpdatePhase::Error;
                    self.ui.update.error = Some(msg.clone());
                    self.message = msg;
                }
            }
        }
    }
    fn receive_update_events(&mut self, ctx: &egui::Context) {
        let mut drained = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.update_rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => drained.push(ev),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        } else {
            return;
        }
        let mut clear_rx = disconnected;
        for ev in drained {
            match ev {
                crate::updater::UpdateEvent::CheckFinished(result) => {
                    clear_rx = true;
                    match result {
                        Ok(crate::updater::CheckOutcome::UpToDate { latest_checked }) => {
                            self.ui.workspace.update_last_checked_utc =
                                Some(crate::updater::current_unix_secs());
                            self.save_workspace();
                            self.ui.update.phase = ui::UpdatePhase::UpToDate;
                            self.ui.update.latest_checked = latest_checked;
                            self.ui.update.available = None;
                            self.ui.update.staged = None;
                            self.ui.update.error = None;
                            if self.update_check_manual {
                                self.message = "当前已是最新版 Proxy Pilot。".into();
                            }
                        }
                        Ok(crate::updater::CheckOutcome::Available(info)) => {
                            self.ui.workspace.update_last_checked_utc =
                                Some(crate::updater::current_unix_secs());
                            let skipped = !self.update_check_manual
                                && self.ui.workspace.update_skipped_version.as_deref()
                                    == Some(info.version.as_str());
                            self.save_workspace();
                            if skipped {
                                self.ui.update.phase = ui::UpdatePhase::UpToDate;
                                self.ui.update.latest_checked = Some(info.version);
                                self.ui.update.available = None;
                                self.ui.update.staged = None;
                                self.ui.update.error = None;
                            } else {
                                let ver = info.version.clone();
                                self.ui.update.latest_checked = Some(ver.clone());
                                self.ui.update.available = Some(info);
                                self.ui.update.staged = None;
                                self.ui.update.phase = ui::UpdatePhase::Available;
                                self.ui.update.error = None;
                                if self.update_check_manual {
                                    self.message =
                                        format!("发现新版本 Proxy Pilot v{ver}，可下载更新。");
                                }
                            }
                        }
                        Err(error) => {
                            if self.update_check_manual {
                                self.ui.update.phase = ui::UpdatePhase::Error;
                                self.ui.update.error = Some(error.clone());
                                self.message = error;
                            } else {
                                self.ui.update.phase = ui::UpdatePhase::Idle;
                                self.next_auto_check_at =
                                    Instant::now() + Duration::from_secs(3600);
                            }
                        }
                    }
                }
                crate::updater::UpdateEvent::DownloadProgress { downloaded, total } => {
                    self.ui.update.downloaded_bytes = downloaded;
                    if total.is_some() {
                        self.ui.update.total_bytes = total;
                    }
                    ctx.request_repaint();
                }
                crate::updater::UpdateEvent::DownloadFinished(result) => {
                    clear_rx = true;
                    self.update_cancel = None;
                    match result {
                        Ok(staged) => {
                            let ver = staged.info.version.clone();
                            self.ui.update.available = Some(staged.info.clone());
                            self.ui.update.staged = Some(staged);
                            self.ui.update.phase = ui::UpdatePhase::ReadyToInstall;
                            self.ui.update.error = None;
                            self.message = format!(
                                "Proxy Pilot v{ver} 已下载并完成 SHA-256 校验，可立即重启更新。"
                            );
                        }
                        Err(error) => {
                            self.ui.update.phase = ui::UpdatePhase::Error;
                            self.ui.update.error = Some(error.clone());
                            self.message = error;
                        }
                    }
                }
            }
        }
        if clear_rx {
            self.update_rx = None;
        }
    }
}
impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if !self.exit {
            self.stash_draft();
        }
        if let Some(wakeup) = &self.wakeup {
            wakeup.close();
        }
    }
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive();
        self.receive_dependencies();
        self.receive_update_events(ctx);
        self.maybe_auto_check_updates(ctx);
        self.maybe_resume_post_update_ssh();
        self.flush_draft_if_due();
        ctx.request_repaint_after(Duration::from_millis(300));
        #[cfg(windows)]
        {
            let tray_state = crate::tray::State {
                status: self.tray_status(),
                can_write: self.write_blocker().is_none(),
                can_stop: self.ui.connected && !self.busy && self.ui.uncertain.is_none(),
                can_exit_gui: !self.busy && !self.shutdown_requested && self.ui.uncertain.is_none(),
                running: self.is_running(),
                quitting: self.shutdown_requested,
            };
            let profiles = self
                .profiles
                .iter()
                .map(|p| {
                    let running = self.is_running() && self.committed_id() == Some(p.id.as_str());
                    let label = format!(
                        "{}{}{}",
                        self.ui.workspace.name(&p.id),
                        if running { " · 运行中" } else { "" },
                        if p.id == self.profile_id {
                            " · 正在编辑"
                        } else {
                            ""
                        }
                    );
                    (p.id.clone(), label)
                })
                .collect();
            if let Some(tray) = &mut self.tray {
                tray.update(tray_state, profiles);
            }
            let actions = self.tray.as_ref().map(|t| t.actions()).unwrap_or_default();
            for action in actions {
                self.tray_action(&action, ctx);
            }
        }
        self.advance_background_hide(ctx);
        if self
            .activation
            .as_ref()
            .is_some_and(crate::single_instance::ActivationHandle::take_open)
        {
            self.reveal_window(ctx);
        }
        self.advance_shutdown();
        if self.exit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            if let Some(wakeup) = &self.wakeup {
                wakeup.request();
            } else {
                ctx.request_repaint();
            }
            return;
        }
        #[cfg(windows)]
        {
            if ctx.input(|i| i.viewport().close_requested()) && self.tray.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }
        #[cfg(windows)]
        let close_exits = self.tray.is_none();
        #[cfg(not(windows))]
        let close_exits = true;
        if close_exits && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.request_exit(ui::ExitKind::Gui);
            ctx.request_repaint();
        }
        let poll_interval = if self
            .status
            .as_ref()
            .and_then(|s| s.proxy_availability.as_ref())
            .is_some_and(|a| a.checking)
        {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        if self.last_poll.elapsed() > poll_interval && !self.busy && !self.shutdown_requested {
            self.send(Command::GetStatus);
            if self.ui.page == Page::Logs && !self.ui.logs_paused {
                self.send(Command::GetLogs);
            }
            if !self.ui.ssh_state.forwards.is_empty()
                && (self.ui.page == Page::Overview
                    || (self.ui.page == Page::Profiles
                        && self.ui.profile_tab == ui::ProfileTab::PortForward))
            {
                self.send(Command::GetSshState);
            }
            self.last_poll = Instant::now();
        }
        self.render(ctx);
    }
}
pub(crate) fn default_config() -> String {
    serde_json::to_string_pretty(&serde_json::json!({"log":{"loglevel":"warning"},"inbounds":[{"tag":"socks-in","listen":"127.0.0.1","port":10808,"protocol":"socks","settings":{"udp":true}},{"tag":"http-in","listen":"127.0.0.1","port":10809,"protocol":"http","settings":{}}],"outbounds":[{"tag":"direct","protocol":"freedom"}]})).unwrap()
}
fn diff_lines(old: &str, new: &str) -> Vec<String> {
    let old: Vec<_> = old.lines().collect();
    let new: Vec<_> = new.lines().collect();
    let mut lines = vec![];
    for i in 0..old.len().max(new.len()) {
        if old.get(i) != new.get(i) {
            if let Some(v) = old.get(i) {
                lines.push(format!("- {v}"));
            }
            if let Some(v) = new.get(i) {
                lines.push(format!("+ {v}"));
            }
        }
    }
    lines
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
