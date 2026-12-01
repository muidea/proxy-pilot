use super::*;

impl App {
    pub(in crate::app) fn settings_page(&mut self, ui: &mut egui::Ui) {
        heading(ui, "设置", "管理依赖、启动方式与显示偏好。");
        ui.horizontal_wrapped(|ui| {
            for (tab, label) in [
                (SettingsTab::Core, "Core 与依赖"),
                (SettingsTab::Startup, "启动行为"),
                (SettingsTab::Probe, "代理探测"),
                (SettingsTab::Appearance, "外观"),
                (SettingsTab::Storage, "数据与存储"),
                (SettingsTab::Update, "更新"),
            ] {
                if crate::widgets::pill_tab(ui, label, self.ui.settings_tab == tab).clicked() {
                    self.ui.settings_tab = tab;
                }
            }
        });
        ui.add_space(12.0);
        let before = self.settings_context();
        card(ui, |ui| {
            match self.ui.settings_tab {
                SettingsTab::Core => self.core_settings(ui),
                SettingsTab::Startup => {
                    ui.label(RichText::new("启动行为").strong().size(18.0));
                    ui.add_enabled_ui(self.can_save_settings(), |ui| {
                        ui.checkbox(
                            &mut self.settings.start_on_logon,
                            "登录 Windows 后自启（隐藏到系统托盘）",
                        );
                        ui.label(RichText::new("登录自启不等同于启动 Core。").small().weak());
                        ui.add_space(10.0);
                        ui.checkbox(
                            &mut self.settings.restore_last_state,
                            "启动时恢复上次 Core 运行状态",
                        );
                        ui.label(
                            RichText::new(
                                "上次退出前 Core 正在运行，则组件启动后自动恢复退出前的运行状态与系统代理连接方式（直连/全局/PAC）；手动停止的状态不会恢复。包含动态外部依赖时会跳过自动连接；未分类字段会尝试启动和恢复，失败时由 Core 启动结果兜底。",
                            )
                            .small()
                            .weak(),
                        );
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.settings.connect_on_start, "后台启动后总是自动连接");
                        ui.label(
                            RichText::new(
                                "即使上次为停止状态，也尝试启动上次已成功应用的版本；恢复异常时先处理安全恢复。",
                            )
                            .small()
                            .weak(),
                        );
                    });
                }
                SettingsTab::Probe => self.proxy_probe_settings(ui),
                SettingsTab::Appearance => {
                    ui.label(RichText::new("显示风格").strong().size(18.0));
                    ui.label("立即生效，并记住当前用户的选择。跟随系统会响应系统主题变化。");
                    ui.horizontal_wrapped(|ui| {
                        for (appearance, label) in [
                            (Appearance::Light, "浅色"),
                            (Appearance::Dark, "深色"),
                            (Appearance::System, "跟随系统"),
                        ] {
                            if ui
                                .add_sized(
                                    [130.0, 65.0],
                                    egui::Button::new(label)
                                        .selected(self.appearance == appearance),
                                )
                                .clicked()
                            {
                                self.set_appearance(appearance, ui.ctx());
                            }
                        }
                    });
                    ui.label(
                        RichText::new("状态同时使用文字表达，所有页面、对话框使用一致的显示风格。")
                            .small()
                            .weak(),
                    );
                    ui.separator();
                    ui.label(RichText::new("总览页面").strong().size(16.0));
                    let mut show_activity = self.ui.workspace.overview_show_activity;
                    if ui
                        .checkbox(&mut show_activity, "在总览页显示「最近活动与版本」")
                        .changed()
                    {
                        self.ui.workspace.overview_show_activity = show_activity;
                        self.save_workspace();
                    }
                    ui.label(
                        RichText::new(
                            "默认不显示以保持总览精简；随时可开启或前往「日志」「设置 · Core」查看。",
                        )
                        .small()
                        .weak(),
                    );
                }
                SettingsTab::Storage => {
                    ui.label(RichText::new("数据与存储").strong().size(18.0));
                    ui.label("Windows 默认使用程序安装目录下的 data；显式 --data-dir 参数优先。");
                    ui.label("当前数据目录");
                    ui.add(
                        egui::Label::new(RichText::new(display_path(&self.root)).monospace())
                            .wrap(),
                    );
                    if ui.button("复制目录路径").clicked() {
                        ui.ctx().copy_text(display_path(&self.root));
                    }
                    ui.label(
                        RichText::new(
                            "安装目录需可写。更换数据目录请先退出程序，再通过启动参数指定。",
                        )
                        .weak(),
                    );
                    ui.separator();
                    ui.label("草稿与配置显示名称保存在本数据目录中，草稿不改变已应用的原生配置。草稿可能包含节点认证信息，请与正式配置一起妥善保管。");
                    ui.separator();
                    ui.label("会话日志");
                    let log_path = self.root.join("logs/supervisor.log");
                    ui.add(
                        egui::Label::new(RichText::new(display_path(&log_path)).monospace()).wrap(),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("复制日志路径").clicked() {
                            ui.ctx().copy_text(display_path(&log_path));
                            self.message = "已复制会话日志路径到剪贴板。".into();
                        }
                        if ui.button("复制日志内容").clicked() {
                            self.copy_session_logs(ui.ctx());
                        }
                        #[cfg(windows)]
                        if ui.button("导出会话日志…").clicked() {
                            self.export_session_logs_with_dialog();
                        }
                    });
                    ui.label(
                        RichText::new(
                            "日志带 UTC 时间戳与操作/代次上下文，凭据字段自动脱敏；超过 4 MiB 轮转一个备份，备份保留 7 天。",
                        )
                        .small()
                        .weak(),
                    );
                }
                SettingsTab::Update => self.update_settings(ui),
            }
            if matches!(
                self.ui.settings_tab,
                SettingsTab::Core | SettingsTab::Startup
            ) {
                ui.separator();
                if primary(ui, "保存设置", self.can_save_settings()) {
                    self.core_path = to_portable_string(&self.root, &self.core_path);
                    self.asset_root = to_portable_string(&self.root, &self.asset_root);
                    self.settings.core_path = self.core_path.clone().into();
                    self.send(Command::SaveSettings {
                        settings: self.settings.clone(),
                    });
                }
                if self.status.as_ref().is_some_and(|s| s.recovery_required)
                    && self.can_save_settings()
                {
                    ui.label(
                        RichText::new("当前处于安全恢复状态，仍可修改并保存启动或路径设置（如取消开机自启）；运行变更请先处理恢复。")
                            .small()
                            .weak(),
                    );
                }
                ui.label(
                    RichText::new("保存设置不会替换运行中的 Core；请重新检查配置并确认应用。")
                        .small()
                        .weak(),
                );
            }
        });
        if before != self.settings_context() {
            self.settings_edited();
        }
    }
    pub(in crate::app) fn core_settings(&mut self, ui: &mut egui::Ui) {
        let enabled = self.can_save_settings();
        ui.label(RichText::new("Core 与依赖").strong().size(18.0));
        ui.label("从官方来源准备 Xray Core、geoip.dat 与 geosite.dat，校验后按版本管理。");
        ui.hyperlink_to(
            "打开 XTLS / Xray-core 官方发布页",
            "https://github.com/XTLS/Xray-core/releases",
        );
        if !cfg!(windows) {
            ui.label(
                RichText::new(
                    "自动安装当前支持 Windows x64；本平台请手动指定官方 Core 与资源目录。",
                )
                .weak(),
            );
        }
        ui.horizontal(|ui| {
            ui.label("官方版本");
            ui.add(singleline(&mut self.dependency_version, 160.0));
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    enabled && cfg!(windows) && self.dependency_job.is_none(),
                    egui::Button::new("下载 / 修复官方依赖"),
                )
                .clicked()
            {
                self.start_dependencies("Install", "", Some(ui.ctx().clone()));
            }
            if ui
                .add_enabled(
                    cfg!(windows) && self.dependency_job.is_none(),
                    egui::Button::new("检查已安装依赖"),
                )
                .clicked()
            {
                self.start_dependencies("Status", "", Some(ui.ctx().clone()));
            }
        });
        if self.dependency_job.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label("正在下载或校验依赖，可能需要数分钟；完成后不会覆盖期间的新设置。");
            });
        }
        if !self.dependency_message.is_empty() {
            ui.label(&self.dependency_message);
        }
        for installation in self.dependency_report.installations.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "{} · {}",
                    installation.version,
                    if installation.valid {
                        "已验证"
                    } else {
                        "需要修复"
                    }
                ));
                if ui
                    .add_enabled(
                        enabled
                            && cfg!(windows)
                            && installation.valid
                            && self.dependency_job.is_none(),
                        egui::Button::new("选用此版本"),
                    )
                    .clicked()
                {
                    self.dependency_version = installation.version;
                    self.start_dependencies(
                        "Select",
                        &installation.install_id,
                        Some(ui.ctx().clone()),
                    );
                }
            });
            if let Some(error) = installation.error {
                egui::CollapsingHeader::new("依赖检查详情")
                    .id_salt(installation.install_id)
                    .show(ui, |ui| {
                        ui.monospace(error);
                    });
            }
        }
        ui.separator();
        ui.add_enabled_ui(enabled, |ui| {
            ui.label("下次检查 / 应用使用的官方 Core（相对于数据目录，或跨盘绝对路径）");
            path_input(ui, &mut self.core_path);
            #[cfg(windows)]
            if ui.button("选择已有 Core…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Xray Core", &["exe"])
                    .pick_file()
            {
                self.core_path = to_portable_string(&self.root, &path.to_string_lossy());
                if let Some(parent) = path.parent() {
                    self.asset_root = to_portable_string(&self.root, &parent.to_string_lossy());
                }
            }
            ui.label("资源目录（geo 文件及相对证书路径的根目录）");
            path_input(ui, &mut self.asset_root);
            ui.label(
                RichText::new(
                    "仅支持标准 Protobuf .dat 文件（官方版或 Loyalsoldier/v2ray-rules-dat，切勿将 .db/.srs 改名为 .dat）；如需替换社区规则文件，建议放入独立目录并在上方指定。",
                )
                .small()
                .weak(),
            );
        });
        let running = self
            .status
            .as_ref()
            .filter(|_| self.is_running())
            .and_then(|s| s.generation.as_ref());
        line(
            ui,
            "运行中的 Core",
            running
                .map(|g| g.candidate.core.version.as_str())
                .unwrap_or("未运行"),
        );
        if let Some(settings) = &self.ui.saved_settings {
            line(
                ui,
                "已保存的下次使用路径",
                &display_path(&settings.core_path),
            );
        }
        ui.label(
            RichText::new(
                "安装、选用和保存依赖都不会立即更换运行版本；正式应用时使用冻结的 Core 与资源。",
            )
            .small()
            .weak(),
        );
    }
    fn proxy_probe_settings(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("代理可用性自动探测").strong().size(18.0));
        ui.add(
            egui::Label::new(
                RichText::new("修改后热生效，不会重启 Core 或中断现有连接。默认采用轻量 HTTPS/HTTP 204 端到端实测。")
                    .small()
                    .weak(),
            )
            .wrap(),
        );
        ui.separator();
        let can_edit = self.ui.connected && !self.shutdown_requested;
        ui.add_enabled_ui(can_edit, |ui| {
            let mut draft = self.ui.probe_config_draft.clone();
            let before = draft.clone();

            ui.checkbox(
                &mut draft.enabled,
                "启用自动探测（启动/切换配置就绪后立即检测，并按间隔保持准实时）",
            );
            ui.add_space(6.0);
            egui::Grid::new("probe-settings-grid")
                .num_columns(2)
                .min_row_height(CONTROL_HEIGHT)
                .spacing(egui::vec2(12.0, 8.0))
                .show(ui, |ui| {
                    ui.label("前台巡检间隔");
                    let interval_label = format!("每 {} 秒", draft.interval_secs);
                    ui.add_enabled_ui(draft.enabled, |ui| {
                        crate::widgets::exact_width_combo_box(
                            ui,
                            "probe-interval-select",
                            160.0,
                            interval_label,
                            |ui| {
                                for (secs, label) in [
                                    (15u64, "每 15 秒"),
                                    (30, "每 30 秒（推荐）"),
                                    (60, "每 60 秒"),
                                    (120, "每 120 秒"),
                                ] {
                                    ui.selectable_value(&mut draft.interval_secs, secs, label);
                                }
                            },
                        );
                    });
                    ui.end_row();

                    ui.label("单次超时上限");
                    let timeout_label = format!("{} 秒", draft.timeout_secs);
                    crate::widgets::exact_width_combo_box(
                        ui,
                        "probe-timeout-select",
                        160.0,
                        timeout_label,
                        |ui| {
                            for (secs, label) in [
                                (3u64, "3 秒"),
                                (5, "5 秒（默认）"),
                                (8, "8 秒"),
                                (10, "10 秒"),
                            ] {
                                ui.selectable_value(&mut draft.timeout_secs, secs, label);
                            }
                        },
                    );
                    ui.end_row();
                });
            ui.add(
                egui::Label::new(
                    RichText::new("单次偶发失败 3 秒后自动复测，连续 2 次失败才标红")
                        .small()
                        .weak(),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            ui.checkbox(
                &mut draft.tray_throttle,
                "主窗口隐藏到系统托盘后降频至 120 秒（重新打开窗口立即补测）",
            );
            ui.add_space(6.0);
            ui.label("默认探测 URL（支持 https:// 与 http://）");
            crate::widgets::singleline_select_all(
                ui,
                &mut draft.target_url,
                ui.available_width(),
                proxy_model::DEFAULT_PROXY_PROBE_URL,
            );
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("常用预设：").small().weak());
                for (preset, title) in [
                    (
                        "https://cp.cloudflare.com/generate_204",
                        "Cloudflare HTTPS 204（推荐）",
                    ),
                    (
                        "http://cp.cloudflare.com/generate_204",
                        "Cloudflare HTTP 204（免 TLS）",
                    ),
                    ("https://www.gstatic.com/generate_204", "gstatic HTTPS 204"),
                    ("https://www.google.com/generate_204", "Google HTTPS 204"),
                ] {
                    if crate::widgets::compact_chip(ui, title, draft.target_url.trim() == preset)
                        .clicked()
                    {
                        draft.target_url = preset.to_owned();
                    }
                }
            });
            if draft != before {
                self.ui.probe_config_draft = draft;
                self.ui.probe_config_dirty = true;
            }
        });
        ui.separator();
        let can_retest = can_edit
            && self.is_running()
            && self
                .status
                .as_ref()
                .and_then(|s| s.proxy_availability.as_ref())
                .is_none_or(|a| !a.checking && a.state != ProxyAvailabilityState::Unsupported);
        ui.horizontal_wrapped(|ui| {
            if primary(ui, "保存设置（热生效）", can_edit && !self.busy) {
                let config = self.ui.probe_config_draft.clone();
                self.send(Command::SaveProxyProbeConfig { config });
            }
            if ui
                .add_enabled(
                    can_retest && !self.busy,
                    egui::Button::new("保存并立即测一次"),
                )
                .clicked()
            {
                let config = self.ui.probe_config_draft.clone();
                self.send(Command::SaveProxyProbeConfig { config });
                self.send(Command::CheckProxyAvailability { target_url: None });
            }
        });
    }

    fn update_settings(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("软件更新").strong().size(18.0));
        ui.add(
            egui::Label::new(
                RichText::new(
                    "通过 GitHub Releases（HTTPS）检查新版本并校验 SHA-256，仅更新 Proxy Pilot 本体；配置、凭据与 Xray Core / 规则库保持不变。",
                )
                .small()
                .weak(),
            )
            .wrap(),
        );
        ui.separator();

        if let Some((ok, ref msg)) = self.ui.update.last_result_banner.clone() {
            let tone = if ok {
                crate::widgets::BadgeTone::Success
            } else {
                crate::widgets::BadgeTone::Warn
            };
            crate::widgets::banner_box(ui, tone, msg);
            ui.add_space(4.0);
            if crate::widgets::compact_button(ui, "关闭提示").clicked() {
                self.ui.update.last_result_banner = None;
            }
            ui.add_space(6.0);
        }

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("当前版本").weak());
            ui.monospace(format!("v{}", env!("CARGO_PKG_VERSION")));
            let channel_label = match self.ui.workspace.update_channel {
                crate::workspace::UpdateChannel::Stable => "正式版频道",
                crate::workspace::UpdateChannel::Prerelease => "预览版频道（含 RC）",
            };
            crate::widgets::badge(ui, channel_label, crate::widgets::BadgeTone::Muted);
        });
        ui.add_space(8.0);

        let mut auto_check = self.ui.workspace.update_auto_check;
        if ui
            .checkbox(
                &mut auto_check,
                "启动后自动检查 Proxy Pilot 更新（仅提示，不自动下载）",
            )
            .changed()
        {
            self.ui.workspace.update_auto_check = auto_check;
            self.save_workspace();
        }
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            ui.label("接收版本频道");
            let current = self.ui.workspace.update_channel;
            for (channel, label) in [
                (crate::workspace::UpdateChannel::Stable, "正式版"),
                (
                    crate::workspace::UpdateChannel::Prerelease,
                    "预览版（含 RC）",
                ),
            ] {
                if crate::widgets::seg_button(ui, label, current == channel, true).clicked()
                    && current != channel
                {
                    self.ui.workspace.update_channel = channel;
                    self.ui.update.staged = None;
                    self.ui.update.available = None;
                    self.ui.update.phase = UpdatePhase::Idle;
                    self.ui.update.error = None;
                    self.save_workspace();
                }
            }
        });
        ui.add_space(10.0);

        let busy_update = matches!(
            self.ui.update.phase,
            UpdatePhase::Checking | UpdatePhase::Downloading
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!busy_update, egui::Button::new("立即检查更新"))
                .clicked()
            {
                self.start_update_check(Some(ui.ctx().clone()), true);
            }
            if ui.button("打开发布页").clicked() {
                ui.ctx()
                    .open_url(egui::OpenUrl::new_tab(crate::updater::RELEASES_PAGE_URL));
            }
        });
        ui.add_space(10.0);

        crate::widgets::subcard(ui, None, false, |ui| match self.ui.update.phase {
            UpdatePhase::Idle | UpdatePhase::UpToDate => {
                let status_line = match (&self.ui.update.phase, &self.ui.update.latest_checked) {
                    (UpdatePhase::UpToDate, Some(ver)) => {
                        format!("当前已是最新版 Proxy Pilot（已核对 v{ver}）。")
                    }
                    (UpdatePhase::UpToDate, None) => "当前已是最新版 Proxy Pilot。".into(),
                    _ => "尚未检查新版本，可点击上方「立即检查更新」。".into(),
                };
                ui.label(status_line);
                if let Some(ts) = self.ui.workspace.update_last_checked_utc {
                    ui.label(
                        RichText::new(format!(
                            "上次检查：{}",
                            format_relative_check_time(ts, crate::updater::current_unix_secs())
                        ))
                        .small()
                        .weak(),
                    );
                }
                if let Some(skipped) = self.ui.workspace.update_skipped_version.clone() {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("已忽略提示版本：v{skipped}"))
                                .small()
                                .weak(),
                        );
                        if crate::widgets::compact_button(ui, "恢复提示").clicked() {
                            self.ui.workspace.update_skipped_version = None;
                            self.save_workspace();
                        }
                    });
                }
            }
            UpdatePhase::Checking => {
                ui.horizontal_wrapped(|ui| {
                    ui.spinner();
                    ui.label("正在通过 HTTPS 连接 GitHub Releases 检查更新…");
                });
            }
            UpdatePhase::Available => {
                if let Some(info) = self.ui.update.available.clone() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("发现新版本 v{}", info.version))
                                .strong()
                                .size(15.0),
                        );
                        if info.prerelease {
                            crate::widgets::badge(ui, "预览版", crate::widgets::BadgeTone::Warn);
                        }
                        crate::widgets::badge(
                            ui,
                            &crate::updater::format_bytes(info.asset_size),
                            crate::widgets::BadgeTone::Muted,
                        );
                    });
                    if !info.published_at.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "发布时间：{} · 安装包：{}",
                                info.published_at, info.asset_name
                            ))
                            .small()
                            .weak(),
                        );
                    }
                    if !info.body.trim().is_empty() {
                        ui.add_space(6.0);
                        let preview: String =
                            info.body.lines().take(6).collect::<Vec<_>>().join("\n");
                        ui.add(egui::Label::new(RichText::new(preview).small()).wrap());
                    }
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if primary(ui, "下载更新", true) {
                            self.start_update_download(Some(ui.ctx().clone()));
                        }
                        if ui.button("查看详情").clicked() {
                            self.ui.dialog = Some(Dialog::AppUpdate);
                        }
                        if ui.button("跳过此版本").clicked() {
                            self.skip_update_version(&info.version);
                        }
                    });
                }
            }
            UpdatePhase::Downloading => {
                let target = self
                    .ui
                    .update
                    .available
                    .as_ref()
                    .map(|i| i.version.as_str())
                    .unwrap_or("新版");
                ui.label(RichText::new(format!("正在下载 v{target} 并实时校验 SHA-256…")).strong());
                ui.add_space(4.0);
                let downloaded = self.ui.update.downloaded_bytes;
                let total = self.ui.update.total_bytes;
                let progress = match total {
                    Some(t) if t > 0 => (downloaded as f32 / t as f32).clamp(0.0, 1.0),
                    _ => 0.0,
                };
                ui.add(egui::ProgressBar::new(progress).show_percentage());
                let total_str = total
                    .map(crate::updater::format_bytes)
                    .unwrap_or_else(|| "未知大小".into());
                ui.label(
                    RichText::new(format!(
                        "已下载 {} / {}",
                        crate::updater::format_bytes(downloaded),
                        total_str
                    ))
                    .small()
                    .weak(),
                );
                ui.add_space(6.0);
                if ui.button("取消下载").clicked() {
                    self.cancel_update_download();
                }
            }
            UpdatePhase::ReadyToInstall => {
                if let Some(staged) = self.ui.update.staged.clone() {
                    crate::widgets::banner_box(
                        ui,
                        crate::widgets::BadgeTone::Success,
                        &format!(
                            "v{} 已下载并通过 SHA-256 校验，可随时重启替换程序文件。",
                            staged.info.version
                        ),
                    );
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("SHA-256：{}", staged.sha256))
                                .small()
                                .monospace()
                                .weak(),
                        )
                        .wrap(),
                    );
                    ui.add_space(8.0);
                    let can_restart =
                        !self.busy && !self.shutdown_requested && self.ui.uncertain.is_none();
                    ui.horizontal_wrapped(|ui| {
                        if primary(ui, "立即重启并更新", can_restart) {
                            self.begin_restart_to_update();
                        }
                        if ui.button("查看详情").clicked() {
                            self.ui.dialog = Some(Dialog::AppUpdate);
                        }
                    });
                }
            }
            UpdatePhase::Error => {
                let err = self
                    .ui
                    .update
                    .error
                    .as_deref()
                    .unwrap_or("检查或下载更新时发生错误。");
                crate::widgets::banner_box(ui, crate::widgets::BadgeTone::Danger, err);
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("重试检查").clicked() {
                        self.start_update_check(Some(ui.ctx().clone()), true);
                    }
                    if self.ui.update.available.is_some() && ui.button("重新下载").clicked() {
                        self.start_update_download(Some(ui.ctx().clone()));
                    }
                    if ui.button("打开发布页").clicked() {
                        ui.ctx()
                            .open_url(egui::OpenUrl::new_tab(crate::updater::RELEASES_PAGE_URL));
                    }
                });
            }
        });
    }

    pub(in crate::app) fn setup(&mut self, ui: &mut egui::Ui) {
        if !self.ui.settings_loaded || !self.ui.profiles_loaded {
            heading(ui, "欢迎使用 Proxy Pilot", "正在读取已有配置与设置…");
            ui.spinner();
            return;
        }
        heading(ui, "首次设置", "准备依赖、添加配置，即可检查并启动。");
        ui.horizontal_wrapped(|ui| {
            for (i, label) in ["1  准备依赖", "2  添加配置并启动"].iter().enumerate() {
                let active =
                    (self.ui.setup_step == 0 && i == 0) || (self.ui.setup_step >= 1 && i == 1);
                ui.label(RichText::new(*label).color(if active {
                    accent(ui)
                } else {
                    ui.visuals().weak_text_color()
                }));
            }
        });
        ui.add_space(15.0);
        card(ui, |ui| {
            match self.ui.setup_step {
                0 => {
                    let before = self.settings_context();
                    self.core_settings(ui);
                    if before != self.settings_context() {
                        self.settings_edited();
                    }
                }
                1 => {
                    ui.label(RichText::new("添加第一份配置").strong().size(21.0));
                    ui.label("可粘贴节点分享链接、选择协议模板，或导入已有原生 JSON。保存不会自动接管系统代理。");
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                self.write_blocker().is_none(),
                                egui::Button::new("新建节点 / 链接导入"),
                            )
                            .clicked()
                        {
                            self.begin_create(false, false);
                        }
                        if ui
                            .add_enabled(
                                self.write_blocker().is_none(),
                                egui::Button::new("使用本地直连模板"),
                            )
                            .clicked()
                        {
                            self.begin_create(false, false);
                            self.ui.new_scene = crate::guided_config::Scene::Direct;
                            self.ui.new_name = "本地直连".into();
                        }
                        if ui
                            .add_enabled(
                                self.write_blocker().is_none(),
                                egui::Button::new("导入原生 JSON"),
                            )
                            .clicked()
                        {
                            self.begin_create(true, false);
                        }
                    });
                    if !self.profile_id.is_empty() {
                        line(ui, "已准备配置", self.ui.workspace.name(&self.profile_id));
                        line(ui, "系统代理", mode_name(self.mode));
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("上一步").clicked() {
                            self.ui.setup_step = 0;
                        }
                        if !self.profile_id.is_empty() && ui.button("去配置页微调").clicked()
                        {
                            self.ui.onboarding = false;
                            self.ui.page = Page::Profiles;
                        }
                        if primary(
                            ui,
                            "检查并启动",
                            self.write_blocker().is_none()
                                && !self.profile_id.is_empty()
                                && !self.core_path.is_empty()
                                && !self.ui.draft_conflict,
                        ) {
                            self.validate_and_apply_draft();
                        }
                    });
                }
                _ => {
                    ui.label(RichText::new("检查后再启动").strong().size(21.0));
                    line(ui, "配置", self.ui.workspace.name(&self.profile_id));
                    line(ui, "Core", &display_path_text(&self.core_path));
                    line(ui, "系统代理", mode_name(self.mode));
                    ui.label(RichText::new("启动 Core 不代表其他程序已使用代理，也不代表网络连通性或实际出口已验证。").weak());
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("上一步").clicked() {
                            self.ui.setup_step = 1;
                        }
                        if ui.button("先编辑配置").clicked() {
                            self.ui.onboarding = false;
                            self.ui.page = Page::Profiles;
                        }
                        if primary(
                            ui,
                            "检查并启动",
                            self.write_blocker().is_none()
                                && !self.profile_id.is_empty()
                                && !self.core_path.is_empty()
                                && !self.ui.draft_conflict,
                        ) {
                            self.validate_and_apply_draft();
                        }
                    });
                }
            }
            ui.add_space(15.0);
            ui.horizontal_wrapped(|ui| {
                if self.ui.setup_step == 0
                    && primary(
                        ui,
                        "下一步：添加配置",
                        self.write_blocker().is_none() && !self.core_path.is_empty(),
                    )
                {
                    self.core_path = to_portable_string(&self.root, &self.core_path);
                    self.asset_root = to_portable_string(&self.root, &self.asset_root);
                    self.settings.core_path = self.core_path.clone().into();
                    self.ui.advance_setup_after_save = true;
                    self.send(Command::SaveSettings {
                        settings: self.settings.clone(),
                    });
                }
                if ui.button("稍后设置，进入总览").clicked() {
                    self.ui.onboarding = false;
                }
            });
        });
    }
}

fn format_relative_check_time(checked_unix: u64, now_unix: u64) -> String {
    let diff = now_unix.saturating_sub(checked_unix);
    if diff < 60 {
        "刚刚".into()
    } else if diff < 3600 {
        format!("{} 分钟前", diff / 60)
    } else if diff < 86_400 {
        format!("{} 小时前", diff / 3600)
    } else {
        format!("{} 天前", diff / 86_400)
    }
}
