use super::*;
use eframe::egui::{self, RichText};

#[derive(Default)]
pub struct State {
    pub template: Template,
    pub focus: Option<String>,
    pub notice: Option<String>,
    pub native: bool,
    pub pf_refs: BTreeMap<String, (usize, usize)>,
    pub pf_names: BTreeMap<String, String>,
    pub expanded_nodes: std::collections::BTreeSet<usize>,
}
#[derive(Default)]
pub struct Outcome {
    pub changed: bool,
    pub names_changed: bool,
    pub raw: bool,
    pub port_forward: bool,
    pub share_node: Option<usize>,
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Required,
    Secret,
    Port,
}

fn field(
    ui: &mut egui::Ui,
    value: &mut Value,
    path: &str,
    label: &str,
    hint: &str,
    kind: Kind,
    focus: Option<&str>,
) -> bool {
    ui.push_id(path, |ui| {
        ui.label(label);
        let current = value.pointer(path);
        if current.is_some_and(|v| !(v.is_string() || matches!(kind, Kind::Port) && v.is_number()))
        {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "原字段类型与表单不同，请使用原生字段编辑；内容已保留。",
            );
            return false;
        }
        let mut text = current
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_default();
        let presets: &[&str] = if path.ends_with("/method") {
            &[
                "aes-128-gcm",
                "aes-256-gcm",
                "chacha20-ietf-poly1305",
                "2022-blake3-aes-128-gcm",
                "2022-blake3-aes-256-gcm",
                "2022-blake3-chacha20-poly1305",
            ]
        } else if path.ends_with("/fingerprint") {
            &["chrome", "firefox", "safari", "edge", "randomized"]
        } else if path.ends_with("/flow") {
            &["", "xtls-rprx-vision"]
        } else {
            &[]
        };
        let mut preset_changed = false;
        if !presets.is_empty() {
            ui.menu_button("选择常用值…", |ui| {
                for preset in presets {
                    if ui
                        .button(if preset.is_empty() { "留空" } else { preset })
                        .clicked()
                    {
                        text = (*preset).into();
                        preset_changed = true;
                        ui.close();
                    }
                }
            });
        }
        let show_id = ui.make_persistent_id("show-secret");
        let mut show_secret = ui
            .data_mut(|data| data.get_temp::<bool>(show_id))
            .unwrap_or(false);
        if matches!(kind, Kind::Secret) {
            ui.checkbox(&mut show_secret, "显示认证信息");
            ui.data_mut(|data| data.insert_temp(show_id, show_secret));
        }
        let response = ui.add(
            crate::widgets::singleline(&mut text, f32::INFINITY)
                .hint_text(hint)
                .password(matches!(kind, Kind::Secret) && !show_secret),
        );
        if focus.is_some_and(|f| f == path) {
            response.request_focus();
            response.scroll_to_me(Some(egui::Align::Center));
        }
        let changed = response.changed() || preset_changed;
        if changed {
            let replacement = if matches!(kind, Kind::Port) {
                text.parse::<u64>()
                    .map(Value::from)
                    .unwrap_or_else(|_| Value::String(text.clone()))
            } else {
                Value::String(text.clone())
            };
            if let Err(error) = patch(value, path, replacement) {
                ui.colored_label(ui.visuals().warn_fg_color, error);
                return false;
            }
        }
        if text.trim().is_empty() && !matches!(kind, Kind::Text) {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "待补充：请填写节点提供方给出的信息。",
            );
        } else if matches!(kind, Kind::Port)
            && text.parse::<u16>().ok().filter(|p| *p > 0).is_none()
        {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "端口应为 1–65535 的整数；当前输入作为草稿保留。",
            );
        }
        changed
    })
    .inner
}

fn choice(
    ui: &mut egui::Ui,
    value: &mut Value,
    path: &str,
    label: &str,
    default: &str,
    choices: &[(&str, &str)],
) -> bool {
    ui.label(label);
    if value.pointer(path).is_some_and(|v| !v.is_string()) {
        ui.label("字段类型不符，请使用原始 JSON 修正。");
        return false;
    }
    let original = value
        .pointer(path)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_owned();
    let mut selected = original.clone();
    let label = choices
        .iter()
        .find(|(v, _)| *v == selected)
        .map(|(_, l)| (*l).to_owned())
        .unwrap_or_else(|| selected.clone());
    egui::ComboBox::from_id_salt(path)
        .width(ui.available_width().min(420.0))
        .selected_text(label)
        .show_ui(ui, |ui| {
            for (v, label) in choices {
                ui.selectable_value(&mut selected, (*v).into(), *label);
            }
        });
    if original != selected {
        return patch(value, path, Value::String(selected)).is_ok();
    }
    false
}

fn entry_picker(
    ui: &mut egui::Ui,
    node: &mut Value,
    path: &str,
    label: &str,
    seed: Value,
    focus: Option<&str>,
) -> (usize, bool) {
    let id = ui.make_persistent_id(("entry-picker", path));
    let count = node
        .pointer(path)
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut selected = ui
        .data_mut(|d| d.get_temp::<usize>(id))
        .unwrap_or(0)
        .min(count.saturating_sub(1));
    if let Some(index) = focus
        .and_then(|f| f.strip_prefix(&format!("{path}/")))
        .and_then(|f| f.split('/').next())
        .and_then(|f| f.parse::<usize>().ok())
    {
        selected = index.min(count.saturating_sub(1));
    }
    let mut changed = false;
    let add_label = format!("添加{label}");
    let del_label = format!("删除此{label}");
    let trail_w = crate::widgets::measure_button_width(ui, &add_label, false)
        + ui.spacing().item_spacing.x
        + crate::widgets::measure_button_width(ui, &del_label, false);
    let mut entry_state = (&mut selected, &mut changed, node);
    crate::widgets::responsive_input_row(
        ui,
        &mut entry_state,
        None,
        trail_w,
        110.0,
        |ui, (selected, _, _), avail_combo_w| {
            let combo_w = avail_combo_w.clamp(110.0, 180.0);
            crate::widgets::exact_width_combo_box(
                ui,
                ("entries", path),
                combo_w,
                format!("{label} {} / {}", **selected + 1, count.max(1)),
                |ui| {
                    for index in 0..count {
                        ui.selectable_value(*selected, index, format!("{label} {}", index + 1));
                    }
                },
            );
        },
        |ui, (selected, changed, node)| {
            if ui.button(&add_label).clicked() {
                if node.pointer(path).is_none() {
                    **changed |= patch(node, path, json!([])).is_ok();
                }
                if let Some(entries) = node.pointer_mut(path).and_then(Value::as_array_mut) {
                    entries.push(seed);
                    **selected = entries.len() - 1;
                    **changed = true;
                }
            }
            if ui
                .add_enabled(count > 1, egui::Button::new(&del_label))
                .clicked()
                && let Some(entries) = node.pointer_mut(path).and_then(Value::as_array_mut)
            {
                entries.remove(**selected);
                **selected = (**selected).min(entries.len() - 1);
                **changed = true;
            }
        },
    );
    ui.data_mut(|d| d.insert_temp(id, selected));
    (selected, changed)
}

pub fn node_form(ui: &mut egui::Ui, node: &mut Value, focus: Option<&str>) -> bool {
    let protocol = node
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if !matches!(
        protocol.as_str(),
        "vless" | "vmess" | "trojan" | "shadowsocks" | "socks" | "http"
    ) {
        ui.label("此协议保留原生编辑方式，可在下方高级编辑中补充。");
        return false;
    }
    let count_path = if matches!(protocol.as_str(), "vless" | "vmess") {
        "/settings/vnext"
    } else {
        "/settings/servers"
    };
    let seed = if protocol == "vless" {
        json!({"users":[{"encryption":"none"}]})
    } else if protocol == "vmess" {
        json!({"users":[{"security":"auto"}]})
    } else {
        json!({})
    };
    let (server_index, mut changed) = entry_picker(ui, node, count_path, "服务器", seed, focus);
    let server = format!("{count_path}/{server_index}");
    let mut user_index = 0;
    if matches!(protocol.as_str(), "vless" | "vmess") {
        let seed = if protocol == "vless" {
            json!({"encryption":"none"})
        } else {
            json!({"security":"auto"})
        };
        let (index, edited) =
            entry_picker(ui, node, &format!("{server}/users"), "用户", seed, focus);
        user_index = index;
        changed |= edited;
    }
    changed |= field(
        ui,
        node,
        &format!("{server}/address"),
        "服务器地址",
        "域名或 IP 地址，不带协议前缀",
        Kind::Required,
        focus,
    );
    changed |= field(
        ui,
        node,
        &format!("{server}/port"),
        "服务器端口",
        "按服务端资料填写",
        Kind::Port,
        focus,
    );
    match protocol.as_str() {
        "vless" | "vmess" => {
            changed |= field(
                ui,
                node,
                &format!("{server}/users/{user_index}/id"),
                "用户 ID / UUID",
                "服务端提供的用户 ID",
                Kind::Secret,
                focus,
            );
        }
        "trojan" | "shadowsocks" => {
            changed |= field(
                ui,
                node,
                &format!("{server}/password"),
                "密码",
                "服务端提供的密码",
                Kind::Secret,
                focus,
            );
            if protocol == "shadowsocks" {
                changed |= field(
                    ui,
                    node,
                    &format!("{server}/method"),
                    "加密方式",
                    "例如：aes-128-gcm；必须与服务端一致",
                    Kind::Required,
                    focus,
                );
            }
        }
        _ => {
            let auth_path = format!("{server}/users");
            let has_auth = node
                .pointer(&auth_path)
                .is_some_and(|a| a.as_array().is_none_or(|a| !a.is_empty()));
            let mut auth = has_auth;
            if ui.checkbox(&mut auth, "上游需要账号密码认证").changed() {
                // Removal is explicit and scoped to this server's authentication array.
                if auth {
                    changed |= patch(node, &auth_path, json!([{}])).is_ok();
                } else if let Some(server) =
                    node.pointer_mut(&server).and_then(Value::as_object_mut)
                {
                    server.remove("users");
                    changed = true;
                }
            }
            if auth {
                let (index, edited) = entry_picker(ui, node, &auth_path, "账号", json!({}), focus);
                user_index = index;
                changed |= edited;
                changed |= field(
                    ui,
                    node,
                    &format!("{server}/users/{user_index}/user"),
                    "用户名",
                    "上游账号",
                    Kind::Required,
                    focus,
                );
                changed |= field(
                    ui,
                    node,
                    &format!("{server}/users/{user_index}/pass"),
                    "密码",
                    "上游密码",
                    Kind::Secret,
                    focus,
                );
            }
        }
    }
    ui.separator();
    ui.label(RichText::new("安全与传输").strong());
    changed |= choice(
        ui,
        node,
        "/streamSettings/security",
        "连接安全",
        "none",
        &[
            ("none", "无额外 TLS / Reality"),
            ("tls", "TLS"),
            ("reality", "Reality"),
        ],
    );
    match node
        .pointer("/streamSettings/security")
        .and_then(Value::as_str)
    {
        Some("tls") => {
            changed |= field(
                ui,
                node,
                "/streamSettings/tlsSettings/serverName",
                "TLS 服务器名称（SNI）",
                "按服务端资料填写；留空时使用服务器地址",
                Kind::Text,
                focus,
            );
            if node
                .pointer("/streamSettings/tlsSettings/allowInsecure")
                .and_then(Value::as_bool)
                == Some(true)
            {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "原配置关闭了证书验证，请核对安全性。",
                );
                if ui.button("恢复证书验证").clicked() {
                    changed |= patch(
                        node,
                        "/streamSettings/tlsSettings/allowInsecure",
                        json!(false),
                    )
                    .is_ok();
                }
            }
        }
        Some("reality") => {
            changed |= field(
                ui,
                node,
                "/streamSettings/realitySettings/serverName",
                "Reality 服务器名称（SNI）",
                "服务端指定的目标名称",
                Kind::Required,
                focus,
            );
            let key = if node
                .pointer("/streamSettings/realitySettings/password")
                .is_some()
            {
                "password"
            } else {
                "publicKey"
            };
            changed |= field(
                ui,
                node,
                &format!("/streamSettings/realitySettings/{key}"),
                "Reality 公钥",
                "服务端提供的公钥",
                Kind::Required,
                focus,
            );
            changed |= field(
                ui,
                node,
                "/streamSettings/realitySettings/shortId",
                "Short ID",
                "按服务端资料填写；仅在服务端允许时留空",
                Kind::Text,
                focus,
            );
            changed |= field(
                ui,
                node,
                "/streamSettings/realitySettings/fingerprint",
                "客户端指纹",
                "例如 chrome；按节点资料选择",
                Kind::Required,
                focus,
            );
        }
        _ => {}
    }
    changed |= choice(
        ui,
        node,
        "/streamSettings/network",
        "传输方式",
        "tcp",
        &[
            ("tcp", "TCP"),
            ("raw", "RAW"),
            ("ws", "WebSocket"),
            ("grpc", "gRPC"),
            ("httpupgrade", "HTTPUpgrade"),
            ("kcp", "mKCP"),
            ("quic", "QUIC"),
            ("splithttp", "SplitHTTP"),
            ("xhttp", "XHTTP"),
        ],
    );
    match node
        .pointer("/streamSettings/network")
        .and_then(Value::as_str)
    {
        Some("ws") => {
            changed |= field(
                ui,
                node,
                "/streamSettings/wsSettings/path",
                "WebSocket 路径",
                "例如 /；必须与服务端一致",
                Kind::Text,
                focus,
            );
            changed |= field(
                ui,
                node,
                "/streamSettings/wsSettings/headers/Host",
                "WebSocket Host",
                "按服务端资料填写",
                Kind::Text,
                focus,
            );
        }
        Some("grpc") => {
            changed |= field(
                ui,
                node,
                "/streamSettings/grpcSettings/serviceName",
                "gRPC 服务名称",
                "必须与服务端一致",
                Kind::Text,
                focus,
            );
        }
        Some("httpupgrade") => {
            changed |= field(
                ui,
                node,
                "/streamSettings/httpupgradeSettings/path",
                "HTTPUpgrade 路径",
                "例如 /；必须与服务端一致",
                Kind::Text,
                focus,
            );
            changed |= field(
                ui,
                node,
                "/streamSettings/httpupgradeSettings/host",
                "HTTPUpgrade Host",
                "按服务端资料填写",
                Kind::Text,
                focus,
            );
        }
        Some("kcp") => {
            changed |= field(
                ui,
                node,
                "/streamSettings/kcpSettings/seed",
                "mKCP 种子",
                "与服务端一致；留空使用默认",
                Kind::Text,
                focus,
            );
        }
        Some("quic") => {
            changed |= field(
                ui,
                node,
                "/streamSettings/quicSettings/security",
                "QUIC 安全",
                "none 或服务端指定值",
                Kind::Text,
                focus,
            );
            changed |= field(
                ui,
                node,
                "/streamSettings/quicSettings/key",
                "QUIC 密钥",
                "按服务端资料填写",
                Kind::Secret,
                focus,
            );
        }
        Some("splithttp" | "xhttp") => {
            let prefix = if node
                .pointer("/streamSettings/network")
                .and_then(Value::as_str)
                == Some("splithttp")
            {
                "/streamSettings/splithttpSettings"
            } else {
                "/streamSettings/xhttpSettings"
            };
            changed |= field(
                ui,
                node,
                &format!("{prefix}/path"),
                "HTTP 路径",
                "例如 /；必须与服务端一致",
                Kind::Text,
                focus,
            );
            changed |= field(
                ui,
                node,
                &format!("{prefix}/host"),
                "HTTP Host",
                "按服务端资料填写",
                Kind::Text,
                focus,
            );
        }
        _ => {}
    }
    egui::CollapsingHeader::new("高级选项").open(focus.filter(|f| f.starts_with(&format!("{server}/users/{user_index}/")) && !f.ends_with("/id")).map(|_| true)).show(ui, |ui| {
        if protocol == "vless" {
            changed |= field(ui, node, &format!("{server}/users/{user_index}/flow"), "Flow", "按服务端资料填写；需要时使用 xtls-rprx-vision", Kind::Text, focus);
            changed |= field(ui, node, &format!("{server}/users/{user_index}/encryption"), "VLESS 加密", "通常为 none；以服务端资料为准", Kind::Required, focus);
        }
        if protocol == "vmess" {
            changed |= field(ui, node, &format!("{server}/users/{user_index}/security"), "VMess 加密", "auto 或服务端指定值", Kind::Text, focus);
        }
        ui.label(RichText::new("其他字段可在下方高级编辑中修改。更改安全或传输方式会保留原有参数，请检查预览后应用。").small().weak());
    });
    changed
}

fn targets(config: &Value, names: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut targets: Vec<_> = config
        .get("outbounds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|n| {
            let tag = n.get("tag").and_then(Value::as_str)?.to_owned();
            let name = node_name(n, names);
            Some((tag, name))
        })
        .collect();
    if let Some(tag) = config.pointer("/api/tag").and_then(Value::as_str) {
        targets.push((tag.into(), format!("API · {tag}")));
    }
    if let Some(portals) = config.pointer("/reverse/portals").and_then(Value::as_array) {
        for portal in portals {
            if let Some(tag) = portal.get("tag").and_then(Value::as_str) {
                targets.push((tag.into(), format!("内部反向代理 · {tag}")));
            }
        }
    }
    targets
}

fn default_picker(ui: &mut egui::Ui, config: &mut Value, names: &BTreeMap<String, String>) -> bool {
    default_picker_with_width(ui, config, names, 420.0)
}

fn default_picker_inline(
    ui: &mut egui::Ui,
    config: &mut Value,
    names: &BTreeMap<String, String>,
    max_width: f32,
) -> bool {
    let Some(nodes) = config.get("outbounds").and_then(Value::as_array) else {
        return false;
    };
    let mut selected = 0;
    ui.label("默认访问方式")
        .on_hover_text("未命中分流规则时采用此方式");
    let combo_w = ui.available_width().clamp(140.0, max_width);
    crate::widgets::exact_width_combo_box(
        ui,
        "default-node",
        combo_w,
        nodes
            .first()
            .map(|n| {
                format!(
                    "{} · {}",
                    node_name(n, names),
                    n["protocol"].as_str().unwrap_or("未知协议")
                )
            })
            .unwrap_or_else(|| "请添加节点".into()),
        |ui| {
            for (index, node) in nodes.iter().enumerate() {
                ui.selectable_value(
                    &mut selected,
                    index,
                    format!(
                        "{} · {}",
                        node_name(node, names),
                        node["protocol"].as_str().unwrap_or("未知协议")
                    ),
                );
            }
        },
    );
    set_default(config, selected)
}

fn default_picker_with_width(
    ui: &mut egui::Ui,
    config: &mut Value,
    names: &BTreeMap<String, String>,
    max_width: f32,
) -> bool {
    ui.horizontal(|ui| default_picker_inline(ui, config, names, max_width))
        .inner
}

fn domain_strategy_picker_inline(ui: &mut egui::Ui, config: &mut Value) -> bool {
    if config
        .pointer("/routing/domainStrategy")
        .is_some_and(|v| !v.is_string())
    {
        ui.label("domainStrategy 字段类型不符，请使用原始 JSON 修正。");
        return false;
    }
    let choices = [
        ("AsIs", "AsIs（仅按传入类型匹配）"),
        (
            "IPIfNonMatch",
            "IPIfNonMatch（域名未命中时解析 IP，推荐用于 GeoIP）",
        ),
        ("IPOnDemand", "IPOnDemand（遇 IP 规则即解析）"),
    ];
    let original = config
        .pointer("/routing/domainStrategy")
        .and_then(Value::as_str)
        .unwrap_or("AsIs")
        .to_owned();
    let mut selected = original.clone();
    ui.label("域名解析策略")
        .on_hover_text("若配置包含 geoip:cn 等 IP 规则，建议设为 IPIfNonMatch");
    let combo_w = ui.available_width().clamp(140.0, 180.0);
    crate::widgets::exact_width_combo_box(
        ui,
        "/routing/domainStrategy",
        combo_w,
        selected.clone(),
        |ui| {
            for (v, label) in choices {
                ui.selectable_value(&mut selected, (*v).into(), label);
            }
        },
    );
    if original != selected {
        return patch(config, "/routing/domainStrategy", Value::String(selected)).is_ok();
    }
    false
}

fn domain_strategy_picker(ui: &mut egui::Ui, config: &mut Value) -> bool {
    ui.horizontal(|ui| domain_strategy_picker_inline(ui, config))
        .inner
}

pub fn edit_nodes(
    ui: &mut egui::Ui,
    config: &mut Value,
    names: &mut BTreeMap<String, String>,
    state: &mut State,
) -> Outcome {
    let mut out = Outcome::default();
    let focus = state.focus.take();
    out.changed |= default_picker(ui, config, names);
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_id_salt("node-template")
            .selected_text(state.template.label())
            .show_ui(ui, |ui| {
                for template in Template::ALL {
                    ui.selectable_value(&mut state.template, template, template.label());
                }
            });
        if ui.button("添加节点").clicked() {
            let tag = next_tag(config, names);
            if config.get("outbounds").is_none() {
                out.changed |= patch(config, "/outbounds", json!([])).is_ok();
            }
            if let Some(nodes) = config.get_mut("outbounds").and_then(Value::as_array_mut) {
                nodes.push(state.template.node(&tag));
                names.insert(tag, format!("{} 节点", state.template.label()));
                let group = if matches!(
                    state.template,
                    Template::VlessReality | Template::VlessTls | Template::Vmess
                ) {
                    "vnext"
                } else {
                    "servers"
                };
                state.focus = Some(format!(
                    "/outbounds/{}/settings/{group}/0/address",
                    nodes.len() - 1
                ));
                out.changed = true;
                out.names_changed = true;
            } else {
                state.notice = Some("出站字段不是数组，请在原始 JSON 中修正。".into());
            }
        }
    });
    ui.label(
        RichText::new("按服务端资料选择模板；地址、端口和认证信息需自行补充。所有修改仅影响草稿。")
            .small()
            .weak(),
    );
    let mut remove = None;
    let mut promote_default = None;
    if let Some(nodes) = config.get_mut("outbounds").and_then(Value::as_array_mut) {
        for (index, node) in nodes.iter_mut().enumerate() {
            let tag = node
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let protocol = node
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("未知协议")
                .to_owned();
            let (active_pf, paused_pf) = state.pf_refs.get(&tag).copied().unwrap_or((0, 0));
            let total_pf = active_pf + paused_pf;
            let addr_summary = node
                .pointer("/settings/vnext/0")
                .or_else(|| node.pointer("/settings/servers/0"))
                .map(|server| {
                    format!(
                        "{}:{}",
                        server["address"].as_str().unwrap_or("待补充地址"),
                        server
                            .get("port")
                            .map(Value::to_string)
                            .unwrap_or_else(|| "待补充端口".into())
                    )
                })
                .unwrap_or_else(|| "本地处理 / 原生配置".into());
            let prefix = format!("/outbounds/{index}");
            let local_focus = focus
                .as_deref()
                .and_then(|f| f.strip_prefix(&format!("{prefix}/")))
                .map(|f| format!("/{f}"));
            let local_focus = local_focus.map(|path| {
                if path.ends_with("/vnext") || path.ends_with("/servers") {
                    format!("{path}/0/address")
                } else if path.ends_with("/users") {
                    format!("{path}/0/id")
                } else {
                    path
                }
            });
            let targeted = focus
                .as_deref()
                .is_some_and(|f| f == prefix || f.starts_with(&format!("{prefix}/")));
            if targeted
                && local_focus
                    .as_deref()
                    .is_some_and(|path| path == "/protocol" || path == "/tag")
            {
                out.raw = true;
            }
            if targeted {
                state.expanded_nodes.insert(index);
            }
            let title = node_name(node, names);
            let is_expanded = state.expanded_nodes.contains(&index);
            let mut node_action = None;
            ui.push_id((&tag, index), |ui| {
                ui.add_space(6.0);
                crate::widgets::subcard(
                    ui,
                    (paused_pf > 0).then_some(crate::widgets::BadgeTone::Warn),
                    false,
                    |ui| {
                        crate::widgets::responsive_header(
                            ui,
                            600.0,
                            |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new(&title).strong().size(15.0));
                                    if !tag.is_empty() {
                                        crate::widgets::mono_badge(
                                            ui,
                                            &tag,
                                            crate::widgets::BadgeTone::Muted,
                                        );
                                    }
                                    crate::widgets::badge(
                                        ui,
                                        &protocol,
                                        crate::widgets::BadgeTone::Accent,
                                    );
                                    if index == 0 {
                                        crate::widgets::badge(
                                            ui,
                                            "默认访问",
                                            crate::widgets::BadgeTone::Success,
                                        );
                                    }
                                    if total_pf > 0 {
                                        crate::widgets::badge(
                                            ui,
                                            &format!("被 {total_pf} 条端口转发引用"),
                                            crate::widgets::BadgeTone::Warn,
                                        );
                                    }
                                });
                            },
                            |ui, rtl| {
                                let can_share =
                                    proxy_config::share_link::is_shareable_protocol(&protocol);
                                let expand_label =
                                    if is_expanded { "收起参数" } else { "编辑参数" };
                                for idx in if rtl { [3, 2, 1, 0] } else { [0, 1, 2, 3] } {
                                    match idx {
                                        0 if index != 0 && ui.button("设为默认").clicked() => {
                                            node_action = Some(0);
                                        }
                                        1 if can_share && ui.button("分享").clicked() => {
                                            node_action = Some(3);
                                        }
                                        2 if ui.button(expand_label).clicked() => {
                                            node_action = Some(1);
                                        }
                                        3 if ui
                                            .add_enabled(
                                                index != 0 && paused_pf == 0,
                                                egui::Button::new("删除节点"),
                                            )
                                            .clicked() =>
                                        {
                                            node_action = Some(2);
                                        }
                                        _ => {}
                                    }
                                }
                            },
                        );
                        match node_action {
                            Some(0) => promote_default = Some(index),
                            Some(1) => {
                                if is_expanded {
                                    state.expanded_nodes.remove(&index);
                                } else {
                                    state.expanded_nodes.insert(index);
                                }
                            }
                            Some(2) => remove = Some(index),
                            Some(3) => out.share_node = Some(index),
                            _ => {}
                        }
                        ui.add(
                            egui::Label::new(RichText::new(&addr_summary).small().monospace().weak())
                                .wrap(),
                        );
                        if paused_pf > 0 {
                            ui.add_space(4.0);
                            crate::widgets::banner_box(
                                ui,
                                crate::widgets::BadgeTone::Warn,
                                &format!(
                                    "有 {paused_pf} 条已停用的端口转发暂存项引用此节点；请先在「端口转发」修改其出口或删除。"
                                ),
                            );
                        }
                        if is_expanded {
                            ui.separator();
                            if !tag.is_empty() {
                                let mut name = node_name(node, names);
                                ui.label("节点显示名称");
                                if ui
                                    .add(crate::widgets::singleline(&mut name, f32::INFINITY))
                                    .changed()
                                {
                                    names.insert(tag.clone(), name.chars().take(80).collect());
                                    out.names_changed = true;
                                }
                            }
                            out.changed |= node_form(ui, node, local_focus.as_deref());
                            if ui.button("查看原生字段").clicked() {
                                out.raw = true;
                            }
                        }
                    });
            });
        }
    } else {
        ui.label("出站字段不是数组，可切换到原始 JSON 修正。");
    }
    if let Some(index) = promote_default
        && set_default(config, index)
    {
        out.changed = true;
        state.notice = None;
    }
    if let Some(index) = remove {
        match remove_node(config, index) {
            Ok(()) => {
                out.changed = true;
                state.notice = None;
            }
            Err(error) => state.notice = Some(error.into()),
        }
    }
    out
}

fn find_outbound_tag(config: &Value, protocol: &str) -> Option<String> {
    config
        .get("outbounds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|n| n.get("protocol").and_then(Value::as_str) == Some(protocol))
        .and_then(|n| n.get("tag"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(crate) fn apply_geosite_bypass_preset(config: &mut Value, state: &mut State) -> bool {
    let direct_tag = match find_outbound_tag(config, "freedom") {
        Some(tag) => tag,
        None => {
            if config.get("outbounds").and_then(Value::as_array).is_none() {
                let _ = patch(config, "/outbounds", json!([]));
            }
            if let Some(outbounds) = config.get_mut("outbounds").and_then(Value::as_array_mut) {
                outbounds.push(json!({"tag": "direct", "protocol": "freedom"}));
                "direct".to_owned()
            } else {
                state.notice = Some("出站字段不是数组，无法自动添加直连出站。".into());
                return false;
            }
        }
    };
    let block_tag = find_outbound_tag(config, "blackhole");
    if config.pointer("/routing/rules").is_none() {
        let _ = patch(config, "/routing/rules", json!([]));
    }
    let Some(rules) = config
        .pointer_mut("/routing/rules")
        .and_then(Value::as_array_mut)
    else {
        state.notice = Some("路由规则字段不是数组，请使用原始 JSON 修正。".into());
        return false;
    };

    let mut additions = vec![json!({
        "type": "field",
        "domain": ["geosite:private", "geosite:cn"],
        "outboundTag": direct_tag
    })];
    if let Some(block) = block_tag {
        additions.push(json!({
            "type": "field",
            "domain": ["geosite:category-ads-all"],
            "outboundTag": block
        }));
    }
    additions.push(json!({
        "type": "field",
        "ip": ["geoip:private", "geoip:cn"],
        "outboundTag": direct_tag
    }));

    let mut changed = false;
    for candidate in additions {
        if !rules.contains(&candidate) {
            rules.push(candidate);
            changed = true;
        }
    }
    let strategy = config
        .pointer("/routing/domainStrategy")
        .and_then(Value::as_str);
    if (strategy.is_none() || strategy == Some("AsIs"))
        && patch(config, "/routing/domainStrategy", json!("IPIfNonMatch")).is_ok()
    {
        changed = true;
    }
    let needs_sniffing = config
        .get("inbounds")
        .and_then(Value::as_array)
        .is_some_and(|inbounds| {
            !inbounds.is_empty()
                && !inbounds.iter().any(|inbound| {
                    inbound
                        .pointer("/sniffing/enabled")
                        .and_then(Value::as_bool)
                        == Some(true)
                })
        });
    if !changed {
        state.notice = Some("当前配置已包含同类 GeoSite/GeoIP 国内外分流规则。".into());
    } else if needs_sniffing {
        state.notice = Some(
            "已添加分流规则并设置 domainStrategy=IPIfNonMatch；若需要纯 IP 流量也命中 geosite，请点击“开启 Sniffing”。"
                .into(),
        );
    }
    changed
}

pub(crate) fn enable_inbound_sniffing(config: &mut Value, state: &mut State) -> bool {
    let Some(inbounds) = config.get_mut("inbounds").and_then(Value::as_array_mut) else {
        state.notice = Some("入站字段不是数组或尚未添加入站，请先检查本地入口。".into());
        return false;
    };
    if inbounds.is_empty() {
        state.notice = Some("尚未添加入站，请先在「本地入口」添加入口。".into());
        return false;
    }
    let mut changed = false;
    let mut skipped_forward = 0usize;
    let mut proxy_count = 0usize;
    for inbound in inbounds {
        let Some(obj) = inbound.as_object_mut() else {
            continue;
        };
        if obj.get("protocol").and_then(Value::as_str) == Some("dokodemo-door") {
            skipped_forward += 1;
            continue;
        }
        proxy_count += 1;
        let sniffing = obj.entry("sniffing").or_insert_with(|| json!({}));
        let Some(sniff_obj) = sniffing.as_object_mut() else {
            continue;
        };
        if sniff_obj.get("enabled").and_then(Value::as_bool) != Some(true) {
            sniff_obj.insert("enabled".into(), json!(true));
            changed = true;
        }
        if !sniff_obj.contains_key("destOverride") {
            sniff_obj.insert("destOverride".into(), json!(["http", "tls", "quic"]));
            changed = true;
        }
        if sniff_obj.get("routeOnly").and_then(Value::as_bool) != Some(true) {
            sniff_obj.insert("routeOnly".into(), json!(true));
            changed = true;
        }
    }
    if proxy_count == 0 {
        state.notice = Some("当前仅包含端口转发入口；固定端口转发默认不开启 Sniffing。".into());
    } else if !changed {
        state.notice = Some(if skipped_forward > 0 {
            "所有代理入站已开启 sniffing（routeOnly: true，已自动跳过端口转发入口）。".into()
        } else {
            "所有入站已开启 sniffing（routeOnly: true）。".into()
        });
    } else if skipped_forward > 0 {
        state.notice = Some(format!(
            "已为代理入站开启 sniffing（routeOnly: true），并自动跳过 {skipped_forward} 条端口转发入口。"
        ));
    }
    changed
}

pub fn edit_routes(
    ui: &mut egui::Ui,
    config: &mut Value,
    names: &BTreeMap<String, String>,
    state: &mut State,
) -> Outcome {
    let mut out = Outcome::default();
    let gap = ui.spacing().item_spacing.x;
    let inline_needed = crate::widgets::measure_label_width(ui, "默认访问方式")
        + gap
        + 200.0
        + gap
        + crate::widgets::measure_label_width(ui, "域名解析策略")
        + gap
        + 180.0
        + 8.0;
    if ui.available_width() >= inline_needed {
        ui.horizontal(|ui| {
            out.changed |= default_picker_inline(ui, config, names, 200.0);
            out.changed |= domain_strategy_picker_inline(ui, config);
        });
    } else {
        out.changed |= default_picker_with_width(ui, config, names, 260.0);
        out.changed |= domain_strategy_picker(ui, config);
    }
    let targets = targets(config, names);
    let focus = state.focus.take();
    ui.label(RichText::new("规则从上到下匹配，先命中的规则生效。重复或重叠规则请核对顺序；未命中时使用默认访问方式。").small().weak());
    ui.horizontal_wrapped(|ui| {
        for (label, protocol) in [
            ("指定网站走代理", "proxy"),
            ("指定网站直连", "freedom"),
            ("阻止访问", "blackhole"),
        ] {
            if ui.button(label).clicked() {
                let target = config
                    .get("outbounds")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .find(|n| {
                        let p = n.get("protocol").and_then(Value::as_str).unwrap_or("");
                        if protocol == "proxy" {
                            !matches!(p, "freedom" | "blackhole")
                        } else {
                            p == protocol
                        }
                    })
                    .and_then(|n| n.get("tag"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(tag) = target {
                    if config.pointer("/routing/rules").is_none() {
                        out.changed |= patch(config, "/routing/rules", json!([])).is_ok();
                    }
                    if let Some(rules) = config
                        .pointer_mut("/routing/rules")
                        .and_then(Value::as_array_mut)
                    {
                        rules.push(json!({"type":"field","domain":[],"outboundTag":tag}));
                        out.changed = true;
                        state.focus = Some(format!("/routing/rules/{}/domain", rules.len() - 1));
                    } else {
                        state.notice = Some("路由规则字段不是数组，请使用原始 JSON 修正。".into());
                    }
                } else {
                    state.notice = Some("请先添加对应的代理节点、直连或阻止出站。".into());
                }
            }
        }
        if ui
            .button("国内外分流预设 (GeoSite)")
            .on_hover_text("添加 geosite:private / geosite:cn / geoip:private / geoip:cn 直连与广告拦截（若存在 blackhole 出站）规则，并设为 IPIfNonMatch")
            .clicked()
        {
            out.changed |= apply_geosite_bypass_preset(config, state);
        }
        if ui
            .button("开启 Sniffing")
            .on_hover_text("为全部入站开启流量嗅探 (http/tls/quic) 并设置 routeOnly: true，确保纯 IP 流量也能还原域名命中 geosite")
            .clicked()
        {
            out.changed |= enable_inbound_sniffing(config, state);
        }
    });
    ui.add_space(4.0);
    crate::widgets::banner_box(
        ui,
        crate::widgets::BadgeTone::Accent,
        "说明：「开启 Sniffing」仅作用于 HTTP/SOCKS/Mixed 代理入口，自动跳过 dokodemo-door 端口转发入口；置顶端口转发规则不计入常规冲突告警。",
    );
    let mut action = None;
    let dokodemo_tags = crate::port_forward::dokodemo_tags(config);
    let pf_inbounds: BTreeMap<String, (String, u16, String, u16, String)> = config
        .get("inbounds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|inbound| {
            let tag = inbound.get("tag").and_then(Value::as_str)?.to_owned();
            if !dokodemo_tags.contains(&tag) {
                return None;
            }
            let listen = inbound
                .get("listen")
                .and_then(Value::as_str)
                .unwrap_or(crate::port_forward::LISTEN_LAN)
                .to_owned();
            let port = inbound
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(0);
            let net = crate::port_forward::network_label(
                inbound
                    .pointer("/settings/network")
                    .and_then(Value::as_str)
                    .unwrap_or("tcp"),
            )
            .to_owned();
            let target_host = inbound
                .pointer("/settings/address")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let target_port = inbound
                .pointer("/settings/port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(0);
            Some((tag, (listen, port, net, target_port, target_host)))
        })
        .collect();
    if let Some(rules) = config
        .pointer_mut("/routing/rules")
        .and_then(Value::as_array_mut)
    {
        for (index, rule) in rules.iter_mut().enumerate() {
            let linked_forward = rule
                .get("inboundTag")
                .and_then(Value::as_array)
                .and_then(|tags| (tags.len() == 1).then(|| tags[0].as_str()).flatten())
                .filter(|tag| {
                    dokodemo_tags.contains(*tag)
                        && crate::port_forward::is_managed_rule_for_tag(rule, tag)
                })
                .map(str::to_owned);
            if let Some(pf_tag) = linked_forward {
                let outbound_tag = rule
                    .get("outboundTag")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let outbound_display = targets
                    .iter()
                    .find(|(t, _)| t == outbound_tag)
                    .map(|(_, name)| name.as_str())
                    .unwrap_or(outbound_tag);
                let pf_title = state
                    .pf_names
                    .get(&pf_tag)
                    .filter(|n| !n.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| pf_tag.clone());
                let endpoint_detail = pf_inbounds
                    .get(&pf_tag)
                    .map(|(listen, port, net, target_port, target_host)| {
                        format!("{listen}:{port} ({net}) → {target_host}:{target_port}")
                    })
                    .unwrap_or_default();
                ui.push_id(index, |ui| {
                    ui.add_space(6.0);
                    egui::Frame::new()
                        .fill(ui.visuals().faint_bg_color)
                        .stroke(egui::Stroke::new(
                            1.0,
                            ui.visuals().selection.stroke.color.linear_multiply(0.55),
                        ))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(12, 9))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            crate::widgets::responsive_header(
                                ui,
                                560.0,
                                |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!("规则 {}", index + 1)).strong(),
                                        );
                                        crate::widgets::badge(
                                            ui,
                                            &format!("端口转发自动置顶 · {pf_title}"),
                                            crate::widgets::BadgeTone::Accent,
                                        );
                                    });
                                },
                                |ui, rtl| {
                                    for idx in if rtl { [1, 0] } else { [0, 1] } {
                                        match idx {
                                            0 if ui.button("前往端口转发").clicked() => {
                                                out.port_forward = true;
                                            }
                                            1 if ui.button("编辑原生规则").clicked() => {
                                                out.raw = true;
                                            }
                                            _ => {}
                                        }
                                    }
                                },
                            );
                            crate::widgets::flow_strip(ui, |ui| {
                                ui.monospace(format!(
                                    "inboundTag: [\"{pf_tag}\"] ({endpoint_detail})"
                                ));
                                ui.label(RichText::new("──▶").small().weak());
                                crate::widgets::badge(
                                    ui,
                                    &format!("outboundTag: {outbound_tag} ({outbound_display})"),
                                    if outbound_tag == "direct" {
                                        crate::widgets::BadgeTone::Success
                                    } else {
                                        crate::widgets::BadgeTone::Accent
                                    },
                                );
                            });
                        });
                });
                continue;
            }
            ui.push_id(index, |ui| {
                ui.add_space(6.0);
                crate::widgets::subcard(ui, None, false, |ui| {
                    let simple = simple_rule(rule);
                    let original_kind = if rule.get("domain").is_some() {
                        "domain"
                    } else {
                        "ip"
                    };
                    let mut match_kind = original_kind.to_owned();
                    crate::widgets::responsive_header(
                        ui,
                        560.0,
                        |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("规则 {}", index + 1)).strong());
                                crate::widgets::badge(
                                    ui,
                                    "常规分流规则",
                                    crate::widgets::BadgeTone::Muted,
                                );
                                if simple {
                                    crate::widgets::exact_width_combo_box(
                                        ui,
                                        "match-kind",
                                        116.0,
                                        if match_kind == "domain" {
                                            "网站 / 域名"
                                        } else {
                                            "IP / CIDR"
                                        },
                                        |ui| {
                                            ui.selectable_value(
                                                &mut match_kind,
                                                "domain".into(),
                                                "网站 / 域名",
                                            );
                                            ui.selectable_value(
                                                &mut match_kind,
                                                "ip".into(),
                                                "IP / CIDR",
                                            );
                                        },
                                    );
                                }
                            });
                        },
                        |ui, rtl| {
                            for idx in if rtl { [2, 1, 0] } else { [0, 1, 2] } {
                                match idx {
                                    0 if ui.add_enabled(index > 0, egui::Button::new("上移")).clicked() => {
                                        action = Some((index, 0));
                                    }
                                    1 if ui.button("下移").clicked() => {
                                        action = Some((index, 1));
                                    }
                                    2 if ui.button("删除规则").clicked() => {
                                        action = Some((index, 2));
                                    }
                                    _ => {}
                                }
                            }
                        },
                    );
                    if simple {
                        if match_kind != original_kind {
                            let value = rule.as_object_mut().unwrap().remove(original_kind).unwrap();
                            rule[&match_kind] = if match_kind == "domain" {
                                domain_lines(
                                    &value
                                        .as_array()
                                        .unwrap()
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                )
                            } else {
                                value
                            };
                            out.changed = true;
                        }
                        let path = if match_kind == "domain" {
                            "/domain"
                        } else {
                            "/ip"
                        };
                        ui.label(if path == "/domain" {
                            "匹配网站 / 域名（每行一项）"
                        } else {
                            "匹配 IP / CIDR（每行一项）"
                        })
                        .on_hover_text(if path == "/domain" {
                            "输入 example.com 匹配此域及子域；精确匹配可填 full:example.com。也支持原生前缀；geosite / geoip 需要相应资源。"
                        } else {
                            "例如 192.0.2.0/24；也支持原生 geoip: 写法。"
                        });
                        let mut text = rule
                            .pointer(path)
                            .and_then(Value::as_array)
                            .unwrap()
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|s| {
                                if path == "/domain" {
                                    s.strip_prefix("domain:").unwrap_or(s)
                                } else {
                                    s
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let response = ui.add(
                            egui::TextEdit::multiline(&mut text)
                                .desired_width(f32::INFINITY)
                                .desired_rows(3),
                        );
                        if focus
                            .as_deref()
                            .is_some_and(|f| f.starts_with(&format!("/routing/rules/{index}/")))
                        {
                            response.scroll_to_me(Some(egui::Align::Center));
                            response.request_focus();
                        }
                        if response.changed() {
                            rule[path.trim_start_matches('/')] = if path == "/domain" {
                                domain_lines(&text)
                            } else {
                                Value::Array(
                                    text.split('\n')
                                        .map(|line| Value::String(line.trim().to_owned()))
                                        .collect(),
                                )
                            };
                            out.changed = true;
                        }
                        if path == "/domain" {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("快捷 GeoSite：").small().weak());
                                for preset in [
                                    "geosite:private",
                                    "geosite:cn",
                                    "geosite:geolocation-!cn",
                                    "geosite:category-ads-all",
                                    "geosite:google",
                                ] {
                                    if ui.button(format!("+ {preset}")).clicked() {
                                        let already = rule
                                            .pointer("/domain")
                                            .and_then(Value::as_array)
                                            .is_some_and(|arr| {
                                                arr.iter()
                                                    .filter_map(Value::as_str)
                                                    .any(|s| s.eq_ignore_ascii_case(preset))
                                            });
                                        if !already {
                                            let mut updated = text.trim_end().to_owned();
                                            if !updated.is_empty() {
                                                updated.push('\n');
                                            }
                                            updated.push_str(preset);
                                            rule["domain"] = domain_lines(&updated);
                                            out.changed = true;
                                        }
                                    }
                                }
                            });
                        }
                        if text.trim().is_empty() || text.lines().any(|s| s.trim().is_empty()) {
                            ui.colored_label(
                                ui.visuals().warn_fg_color,
                                "请补充匹配项，移除空行后检查。",
                            );
                        }
                        out.changed |= choice(
                            ui,
                            rule,
                            "/outboundTag",
                            "处理方式",
                            "",
                            &targets
                                .iter()
                                .map(|(tag, name)| (tag.as_str(), name.as_str()))
                                .collect::<Vec<_>>(),
                        );
                    } else {
                        if focus
                            .as_deref()
                            .is_some_and(|f| f.starts_with(&format!("/routing/rules/{index}")))
                        {
                            out.raw = true;
                        }
                        ui.label("此规则包含组合条件、负载均衡或其他原生字段；内容与顺序保留，请使用高级编辑。");
                        if ui.button("编辑原生规则").clicked() {
                            out.raw = true;
                        }
                    }
                });
            });
        }
        if let Some((index, kind)) = action {
            match kind {
                0 => {
                    rules.swap(index, index - 1);
                    out.changed = true;
                }
                1 if index + 1 < rules.len() => {
                    rules.swap(index, index + 1);
                    out.changed = true;
                }
                2 => {
                    rules.remove(index);
                    out.changed = true;
                }
                _ => {}
            }
        }
        for index in 0..rules.len() {
            if simple_rule(&rules[index])
                && rules[..index].iter().any(|r| {
                    simple_rule(r)
                        && r.get("domain") == rules[index].get("domain")
                        && r.get("ip") == rules[index].get("ip")
                })
            {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!(
                        "规则 {} 的匹配条件与前面相同，可能无法生效；请核对处理方式和顺序。",
                        index + 1
                    ),
                );
            }
        }
    } else if config.pointer("/routing/rules").is_some() {
        ui.label("路由规则不是数组，请使用原始 JSON 修正。");
    }
    out
}

pub fn summary(ui: &mut egui::Ui, config: &Value, names: &BTreeMap<String, String>) {
    let default = config
        .pointer("/outbounds/0")
        .map(|n| {
            format!(
                "{} · {}",
                node_name(n, names),
                n["protocol"].as_str().unwrap_or("未知协议")
            )
        })
        .unwrap_or_else(|| "未显式设置，请核对 Core 默认行为".into());
    ui.label(format!("默认访问：{default}"));
    let rules = config
        .pointer("/routing/rules")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    ui.label(format!("分流规则：{rules} 条，按顺序匹配"));
    if let Some(inbounds) = config.get("inbounds").and_then(Value::as_array) {
        let dokodemo = crate::port_forward::dokodemo_tags(config);
        for inbound in inbounds {
            let tag = inbound.get("tag").and_then(Value::as_str).unwrap_or("");
            let listen = inbound
                .get("listen")
                .and_then(Value::as_str)
                .unwrap_or("使用 Core 默认监听地址");
            let port = inbound
                .get("port")
                .map(Value::to_string)
                .unwrap_or_else(|| "待补充".into());
            let label = if dokodemo.contains(tag) {
                let net = crate::port_forward::network_label(
                    inbound
                        .pointer("/settings/network")
                        .and_then(Value::as_str)
                        .unwrap_or("tcp"),
                );
                let target_host = inbound
                    .pointer("/settings/address")
                    .and_then(Value::as_str)
                    .unwrap_or("待补充");
                let target_port = inbound
                    .pointer("/settings/port")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "待补充".into());
                format!("端口转发 ({net})：{listen}:{port} → {target_host}:{target_port}")
            } else {
                format!(
                    "本地入口：{} · {listen}:{port}",
                    inbound["protocol"].as_str().unwrap_or("未知协议")
                )
            };
            ui.add(egui::Label::new(label).wrap());
        }
    }
}
