use cpui::{Color, FileDialog, IconName, Sizing, Style, Tone, Ui};

use crate::app::{SettingsTab, YunxApp};
use crate::bus::ToastKind;
use crate::theme::{
    ACCENT_PRESETS, CLOUD_PLATFORMS, card_style, empty_state, fmt_ts, page_header,
    platform_display,
};

pub fn render(app: &mut YunxApp, ui: &mut Ui<'_>) {
    // Poll ALL native file dialogs unconditionally every frame (CPUI 0.4.3 rule)
    if let Some(paths) = ui.file_dialog_result("set_dl_dir")
        && let Some(p) = paths.first()
    {
        let s = p.to_string_lossy().into_owned();
        app.settings.download_dir_uri = Some(s.clone());
        app.update_setting("downloadDirUri", &s);
    }
    if let Some(paths) = ui.file_dialog_result("set_aria2_bin")
        && let Some(p) = paths.first()
    {
        let s = p.to_string_lossy().into_owned();
        app.aria2_path_draft = s.clone();
        app.save_aria2_path(&s);
    }
    if let Some(paths) = ui.file_dialog_result("set_ffmpeg_bin")
        && let Some(p) = paths.first()
    {
        let s = p.to_string_lossy().into_owned();
        app.ffmpeg_path_draft = s.clone();
        app.apply_ffmpeg_path(&s);
    }
    if let Some(paths) = ui.file_dialog_result("set_browser_bin")
        && let Some(p) = paths.first()
    {
        let s = p.to_string_lossy().into_owned();
        app.browser_path_draft = s.clone();
        app.save_browser_path(&s);
    }
    if let Some(paths) = ui.file_dialog_result("set_migrate_dir")
        && let Some(p) = paths.first()
    {
        app.migrate_target_dir = p.to_string_lossy().into_owned();
    }
    if let Some(paths) = ui.file_dialog_result("set_auth_export")
        && let Some(p) = paths.first()
    {
        app.auth_backup_path = p.to_string_lossy().into_owned();
    }
    if let Some(paths) = ui.file_dialog_result("set_auth_import")
        && let Some(p) = paths.first()
    {
        app.auth_backup_path = p.to_string_lossy().into_owned();
    }
    if let Some(paths) = ui.file_dialog_result("set_plugin_file")
        && let Some(p) = paths.first()
    {
        app.install_plugin_from_file(p.clone());
    }
    if let Some(paths) = ui.file_dialog_result("set_web_root")
        && let Some(p) = paths.first()
    {
        app.web_download_root_draft = p.to_string_lossy().into_owned();
    }

    page_header(
        ui,
        "设置中心",
        "外观主题、下载引擎、系统浏览器 (CDP)、账号备份、插件与安全存储",
        |ui| {
            if ui.button("刷新状态").outline().icon(IconName::Refresh).clicked() {
                if app.aria2_path_draft.trim().is_empty() {
                    app.aria2_path_autofilled = false;
                }
                if app.ffmpeg_path_draft.trim().is_empty() {
                    app.ffmpeg_path_autofilled = false;
                }
                if app.browser_path_draft.trim().is_empty() {
                    app.browser_path_autofilled = false;
                }
                app.load_settings();
                app.load_host_status();
                app.refresh_downloads();
                app.load_plugins();
                app.load_accounts();
            }
        },
    );

    let t = ui.theme();
    let accent = t.accent;

    ui.scroll().w_fill().h_fill().p(24).gap(16).children(|ui| {
        // Sub-navigation segmented bar
        ui.tabs(
            &mut app.settings_tab,
            &[
                (SettingsTab::Appearance, "外观与窗口"),
                (SettingsTab::Download, "下载与引擎"),
                (SettingsTab::Network, "网络与浏览器"),
                (SettingsTab::Accounts, "账号与备份"),
                (SettingsTab::Plugins, "解析插件"),
                (SettingsTab::Storage, "存储与安全"),
                (SettingsTab::About, "关于与诊断"),
            ],
        );

        match app.settings_tab {
            SettingsTab::Appearance => {
                ui.container(card_style(&t)).children(|ui| {
                    ui.text("主题模式").font_semibold();
                    let mut mode = app.settings.dark_mode;
                    if ui
                        .segmented(&mut mode)
                        .children(|g| {
                            g.item(0, "跟随系统");
                            g.item(1, "浅色");
                            g.item(2, "深色");
                        })
                    {
                        app.settings.dark_mode = mode;
                        app.update_setting("darkMode", &mode.to_string());
                    }

                    ui.text("强调色预设").font_semibold();
                    ui.flow().gap(10).children(|ui| {
                        for preset in ACCENT_PRESETS {
                            let selected = (app.settings.theme_seed_color as u32) == preset.seed;
                            let sw_color = Color::hex(preset.seed);
                            ui.key(preset.name, |ui| {
                                ui.container(
                                    Style::row()
                                        .px(10)
                                        .py(6)
                                        .gap(7)
                                        .items_center()
                                        .bg(if selected {
                                            sw_color.alpha(0.14)
                                        } else {
                                            t.muted
                                        })
                                        .border(
                                            if selected { 2 } else { 1 },
                                            if selected { sw_color } else { t.border },
                                        )
                                        .rounded(999),
                                )
                                .children(|ui| {
                                    ui.container(
                                        Style::row().w(14).h(14).rounded(999).bg(sw_color),
                                    )
                                    .children(|_| {});
                                    if ui.button(preset.name).ghost().small().clicked() {
                                        app.settings.theme_seed_color = preset.seed as i64;
                                        app.update_setting(
                                            "themeSeedColor",
                                            &preset.seed.to_string(),
                                        );
                                    }
                                });
                            });
                        }
                    });

                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("紧凑密度").font_medium();
                            ui.text("减小列表行高和控件间距，适合大屏信息密度").text_sm().muted();
                        });
                        ui.switch(&mut app.compact_mode, "");
                    });

                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("关闭主窗口行为").font_medium();
                            ui.text("最小化到托盘后可在系统托盘点击恢复（Wayland 安全关闭重开）")
                                .text_sm()
                                .muted();
                        });
                        let mut cb = app.settings.close_behavior.clone();
                        let opts = vec![
                            ("minimize".to_string(), "最小化到托盘".to_string()),
                            ("exit".to_string(), "直接退出程序".to_string()),
                        ];
                        if ui.select(&mut cb, &opts).changed() {
                            app.settings.close_behavior = cb.clone();
                            app.update_setting("closeBehavior", &cb);
                        }
                    });

                    let mut clip = app.settings.clipboard_link_detection;
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("自动检测剪贴板分享链接").font_medium();
                            ui.text("复制网盘分享或磁力链接时在解析中心顶部提示").text_sm().muted();
                        });
                        if ui.switch(&mut clip, "").changed() {
                            app.settings.clipboard_link_detection = clip;
                            app.update_setting("clipboardLinkDetection", if clip { "true" } else { "false" });
                        }
                    });
                    let mut notify = app.settings.notification_show_speed;
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("任务完成时发送系统通知").font_medium();
                            ui.text("通过桌面通知中心提醒下载完成状态").text_sm().muted();
                        });
                        if ui.switch(&mut notify, "").changed() {
                            app.settings.notification_show_speed = notify;
                            app.update_setting("notificationShowSpeed", if notify { "true" } else { "false" });
                        }
                    });
                });
            }

            SettingsTab::Download => {
                ui.container(card_style(&t)).children(|ui| {
                    ui.text("下载目录与并发").font_semibold();
                    let mut dl_dir = app.settings.download_dir_uri.clone().unwrap_or_default();
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("默认保存目录").text_sm().w(Sizing::Fixed(110.0));
                        ui.text_input(&mut dl_dir)
                            .placeholder("留空使用 ~/Downloads")
                            .w_fill();
                        if ui.button("浏览").outline().clicked() {
                            ui.show_file_dialog(
                                "set_dl_dir",
                                FileDialog::open_folder().title("选择默认下载目录"),
                            );
                        }
                        if ui.button("保存").primary().clicked() {
                            app.settings.download_dir_uri = Some(dl_dir.clone());
                            app.update_setting("downloadDirUri", &dl_dir);
                        }
                    });

                    ui.row().w_fill().gap(16).items_center().children(|ui| {
                        ui.column().gap(4).w(Sizing::FILL).children(|ui| {
                            ui.text(format!("单任务线程数：{}", app.settings.download_threads))
                                .text_sm();
                            let mut th = app.settings.download_threads as f64;
                            if ui.slider(&mut th, 1.0..=32.0).changed() {
                                app.settings.download_threads = th.round() as i32;
                                app.update_setting(
                                    "downloadThreads",
                                    &app.settings.download_threads.to_string(),
                                );
                            }
                        });
                        ui.column().gap(4).w(Sizing::FILL).children(|ui| {
                            ui.text(format!(
                                "最大并发任务数：{}",
                                app.settings.max_concurrent_downloads
                            ))
                            .text_sm();
                            let mut mc = app.settings.max_concurrent_downloads as f64;
                            if ui.slider(&mut mc, 1.0..=16.0).changed() {
                                app.settings.max_concurrent_downloads = mc.round() as i32;
                                app.update_setting(
                                    "maxConcurrentDownloads",
                                    &app.settings.max_concurrent_downloads.to_string(),
                                );
                            }
                        });
                    });

                    let mut awake = app.settings.keep_awake_while_downloading;
                    if ui.switch(&mut awake, "下载期间阻止系统休眠").changed() {
                        app.settings.keep_awake_while_downloading = awake;
                        app.update_setting("keepAwakeWhileDownloading", if awake { "true" } else { "false" });
                    }
                    let mut dht = app.settings.bt_dht_enabled;
                    if ui.switch(&mut dht, "启用 BT DHT 网络").changed() {
                        app.settings.bt_dht_enabled = dht;
                        app.update_setting("btDhtEnabled", if dht { "true" } else { "false" });
                    }
                    let mut ssl_dl = app.settings.ignore_ssl_cert;
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("忽略 SSL/TLS 证书错误").font_medium();
                                if ssl_dl {
                                    ui.badge("证书校验已关闭").warning();
                                }
                            });
                            ui.text("适用于自签名证书或内网服务器（对 FTPS、aria2 HTTPS、远程种子、插件请求与预览代理生效）")
                                .text_sm()
                                .muted();
                        });
                        if ui.switch(&mut ssl_dl, "").changed() {
                            app.set_ignore_ssl_cert(ssl_dl);
                        }
                    });
                });

                let aria2_ok = app.aria2_status.found && !app.aria2_status.bin_path.is_empty();
                let ffmpeg_detected = app.detected_ffmpeg_path();
                let ffmpeg_ok = !ffmpeg_detected.is_empty();
                ui.container(card_style(&t)).children(|ui| {
                    ui.text("外部工具路径").font_semibold();
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.row().w(Sizing::Fixed(156.0)).gap(6).items_center().children(|ui| {
                            ui.text("aria2 路径").text_sm();
                            ui.badge(if aria2_ok { "已识别" } else { "未找到" })
                                .tone(if aria2_ok { Tone::Success } else { Tone::Warning });
                        });
                        ui.text_input(&mut app.aria2_path_draft)
                            .placeholder("留空自动查找 aria2-next / aria2c")
                            .w_fill();
                        if ui.button("浏览").outline().clicked() {
                            ui.show_file_dialog(
                                "set_aria2_bin",
                                FileDialog::open_file().title("选择 aria2 可执行文件"),
                            );
                        }
                        if ui.button("保存").primary().clicked() {
                            let p = app.aria2_path_draft.clone();
                            app.save_aria2_path(&p);
                        }
                    });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.row().w(Sizing::Fixed(156.0)).gap(6).items_center().children(|ui| {
                            ui.text("ffmpeg 路径").text_sm();
                            ui.badge(if ffmpeg_ok { "已识别" } else { "未找到" })
                                .tone(if ffmpeg_ok { Tone::Success } else { Tone::Warning });
                        });
                        ui.text_input(&mut app.ffmpeg_path_draft)
                            .placeholder("留空自动查找系统 ffmpeg")
                            .w_fill();
                        if ui.button("浏览").outline().clicked() {
                            ui.show_file_dialog(
                                "set_ffmpeg_bin",
                                FileDialog::open_file().title("选择 ffmpeg 可执行文件"),
                            );
                        }
                        if ui.button("保存").primary().clicked() {
                            let p = app.ffmpeg_path_draft.clone();
                            app.apply_ffmpeg_path(&p);
                        }
                    });
                });

                ui.container(card_style(&t)).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.text("BT Tracker 列表").font_semibold();
                        if ui.button("更新推荐列表").outline().small().icon(IconName::Refresh).clicked() {
                            app.fetch_best_trackers();
                        }
                    });
                    ui.text_input(&mut app.settings.bt_trackers)
                        .placeholder("每行或逗号分隔的 Tracker 地址")
                        .multiline(4)
                        .max_rows(6)
                        .w_fill();
                    ui.row().w_fill().justify_end().children(|ui| {
                        if ui.button("保存 Tracker").primary().small().clicked() {
                            let tr = app.settings.bt_trackers.clone();
                            app.update_setting("btTrackers", &tr);
                            app.reapply_aria2_options();
                        }
                    });
                });
            }

            SettingsTab::Network => {
                // System browser (CDP) card — core feature of Option B!
                let detected_browser = app
                    .host_status
                    .get("browserPath")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let browser_ok = !detected_browser.is_empty();
                ui.container(card_style(&t)).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.icon(IconName::Globe).size(17).text_color(accent);
                            ui.text("系统浏览器 (CDP 登录与无头解析)").font_semibold();
                        });
                        ui.badge(if browser_ok { "已就绪" } else { "未检测到" })
                            .tone(if browser_ok { Tone::Success } else { Tone::Warning });
                    });
                    ui.text(if browser_ok {
                        format!("当前检测到：{detected_browser}")
                    } else {
                        "未找到系统 Chromium / Chrome / Edge，请手动指定可执行文件路径。".to_string()
                    })
                    .text_sm()
                    .muted()
                    .mono();
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text_input(&mut app.browser_path_draft)
                            .placeholder("留空自动查找 chromium / google-chrome / msedge")
                            .w_fill();
                        if ui.button("浏览").outline().clicked() {
                            ui.show_file_dialog(
                                "set_browser_bin",
                                FileDialog::open_file().title("选择 Chromium/Chrome/Edge 可执行文件"),
                            );
                        }
                        if ui.button("保存").primary().clicked() {
                            let p = app.browser_path_draft.clone();
                            app.save_browser_path(&p);
                        }
                        if ui.button("检测").outline().clicked() {
                            app.load_host_status();
                            app.push_toast(
                                if browser_ok {
                                    "已检测到可用浏览器"
                                } else {
                                    "未找到 Chromium 内核浏览器"
                                },
                                if browser_ok {
                                    ToastKind::Success
                                } else {
                                    ToastKind::Warning
                                },
                            );
                        }
                    });
                    ui.text(format!(
                        "浏览器扩展桥接端口：{}（支持 Chrome/Firefox 扩展自动接管）",
                        if app.bridge_port > 0 {
                            format!("127.0.0.1:{}", app.bridge_port)
                        } else {
                            "未启动".to_string()
                        }
                    ))
                    .text_size(12)
                    .muted();
                });

                // Proxy card
                ui.container(card_style(&t)).children(|ui| {
                    ui.text("HTTP 代理设置").font_semibold();
                    let mut pmode = app.settings.proxy_mode.clone();
                    if ui.segmented(&mut pmode).children(|g| {
                        g.item("direct".to_string(), "直连");
                        g.item("system".to_string(), "跟随系统");
                        g.item("manual".to_string(), "手动配置");
                    }) {
                        app.settings.proxy_mode = pmode;
                    }
                    if app.settings.proxy_mode == "manual" {
                        let mut port_str = if app.settings.proxy_port > 0 {
                            app.settings.proxy_port.to_string()
                        } else {
                            String::new()
                        };
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.text_input(&mut app.settings.proxy_host)
                                .placeholder("主机（如 127.0.0.1）")
                                .w_fill();
                            ui.container(Style::row().w(120)).children(|ui| {
                                ui.text_input(&mut port_str).placeholder("端口").w_fill();
                            });
                            if let Ok(p) = port_str.trim().parse::<i32>() {
                                app.settings.proxy_port = p;
                            }
                        });
                    }
                    ui.row().w_fill().justify_end().children(|ui| {
                        if ui.button("应用代理设置").primary().small().clicked() {
                            app.apply_proxy_settings();
                        }
                    });

                    let mut h2 = app.settings.http2_enabled;
                    if ui.switch(&mut h2, "启用 HTTP/2").changed() {
                        app.settings.http2_enabled = h2;
                        app.update_setting("http2Enabled", if h2 { "true" } else { "false" });
                    }
                    let mut ssl = app.settings.ignore_ssl_cert;
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("忽略 SSL/TLS 证书错误").font_medium();
                                if ssl {
                                    ui.badge("证书校验已关闭").warning();
                                }
                            });
                            ui.text("关闭后恢复严格证书校验（推荐）；仅在连接自签名/内网服务器时临时开启")
                                .text_sm()
                                .muted();
                        });
                        if ui.switch(&mut ssl, "").changed() {
                            app.set_ignore_ssl_cert(ssl);
                        }
                    });
                });

                // Built-in remote WebUI server card
                let running_url = app.web_running_url.clone();
                let web_running = app.web_server.is_some();
                ui.container(card_style(&t)).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.icon(IconName::Monitor).size(17).text_color(accent);
                            ui.text("远程 WebUI 服务（Axum + HTMX + DaisyUI）").font_semibold();
                        });
                        ui.badge(if web_running { "运行中" } else { "未启动" })
                            .tone(if web_running { Tone::Success } else { Tone::Neutral });
                    });
                    ui.text("支持与桌面端共享核心实时启动，也支持无头命令 `yunx serve` 或独立二进制 `yunx-web` 在 NAS/VPS 部署。")
                        .text_sm()
                        .muted();

                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("监听地址").text_size(12).muted();
                            ui.text_input(&mut app.web_bind_draft)
                                .placeholder("127.0.0.1:8787 或 0.0.0.0:8787")
                                .w_fill();
                        });
                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                            ui.text("访问密码（非回环监听留空自动生成）").text_size(12).muted();
                            ui.text_input(&mut app.web_password_draft)
                                .placeholder("留空则回环免密 / 公网自动生成")
                                .password()
                                .w_fill();
                        });
                    });

                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("下载根目录限制").text_sm().w(Sizing::Fixed(110.0));
                        ui.text_input(&mut app.web_download_root_draft)
                            .placeholder("可选：限制远程只能写入此目录内（防越权）")
                            .w_fill();
                        if ui.button("浏览").outline().clicked() {
                            ui.show_file_dialog(
                                "set_web_root",
                                FileDialog::open_folder().title("选择 WebUI 允许写入的根目录"),
                            );
                        }
                    });

                    if let Some(url) = running_url {
                        ui.container(
                            Style::row()
                                .w_fill()
                                .p(10)
                                .gap(10)
                                .items_center()
                                .justify_between()
                                .bg(t.muted)
                                .rounded(t.radius),
                        )
                        .children(|ui| {
                            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                ui.text(format!("访问地址：{url}")).text_sm().mono().font_semibold();
                                if let Some(ref pw) = app.web_effective_password {
                                    ui.text(format!("当前访问密码：{pw}")).text_size(12).muted().mono();
                                }
                            });
                            ui.row().gap(6).children(|ui| {
                                if ui.button("复制地址").ghost().small().clicked() {
                                    ui.copy_text(&url);
                                    app.push_toast("WebUI 地址已复制", ToastKind::Success);
                                }
                                if ui.button("浏览器打开").outline().small().clicked() {
                                    let _ = open::that_detached(&url);
                                }
                            });
                        });
                    }

                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.text("当前会话有效；长期后台运行建议使用 yunx serve 或独立 yunx-web")
                            .text_size(12)
                            .muted();
                        if web_running {
                            if ui.button("停止 WebUI").danger().small().clicked() {
                                app.stop_web_server();
                            }
                        } else if ui.button("启动 WebUI").primary().small().clicked() {
                            app.start_web_server();
                        }
                    });
                });
            }

            SettingsTab::Accounts => {
                ui.container(card_style(&t)).children(|ui| {
                    ui.text("已登录网盘账号").font_semibold();
                    if app.accounts.is_empty() {
                        empty_state(
                            ui,
                            IconName::Users,
                            "暂无已登录账号",
                            "点击下方任意平台即可使用系统浏览器一键登录",
                        );
                    } else {
                        for (idx, a) in app.accounts.clone().into_iter().enumerate() {
                            ui.key((&a.platform, &a.id, idx), |ui| {
                                ui.row()
                                    .w_fill()
                                    .p(10)
                                    .items_center()
                                    .justify_between()
                                    .bg(t.muted)
                                    .rounded(t.radius)
                                    .children(|ui| {
                                        ui.row().gap(8).items_center().children(|ui| {
                                            ui.badge(platform_display(&a.platform)).primary();
                                            ui.text(if a.nickname.is_empty() {
                                                &a.id
                                            } else {
                                                &a.nickname
                                            })
                                            .font_medium();
                                            if a.is_primary {
                                                ui.badge("主账号").success();
                                            }
                                            ui.text(fmt_ts(a.updated_at)).text_size(11).muted();
                                        });
                                        ui.row().gap(4).children(|ui| {
                                            if !a.is_primary
                                                && ui.button("设为主号").outline().small().clicked()
                                            {
                                                app.set_primary_account(&a.platform, &a.id);
                                            }
                                            if ui.button("移除").danger().small().clicked() {
                                                app.remove_account(&a.platform, &a.id);
                                            }
                                        });
                                    });
                            });
                        }
                    }
                    ui.flow().gap(6).children(|ui| {
                        for p in CLOUD_PLATFORMS {
                            ui.key(p.key, |ui| {
                                if ui.button(format!("+ {}", p.short)).outline().small().clicked() {
                                    app.open_login_modal(p.key, false, true);
                                    ui.open_dialog("login_modal");
                                }
                            });
                        }
                    });
                });

                ui.container(card_style(&t)).children(|ui| {
                    ui.text("加密凭证备份与导入").font_semibold();
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.text_input(&mut app.auth_backup_path)
                            .placeholder("备份文件路径")
                            .w_fill();
                        if ui.button("导出位置").outline().clicked() {
                            ui.show_file_dialog(
                                "set_auth_export",
                                FileDialog::save_file()
                                    .title("选择导出文件")
                                    .file_name("yunx-auth-backup.enc"),
                            );
                        }
                        if ui.button("选择导入").outline().clicked() {
                            ui.show_file_dialog(
                                "set_auth_import",
                                FileDialog::open_file().title("选择凭证备份文件"),
                            );
                        }
                    });
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.text_input(&mut app.auth_backup_pwd)
                            .placeholder("备份加密口令")
                            .password()
                            .w_fill();
                        if ui.button("导出凭证").primary().clicked() {
                            app.export_auth_backup();
                        }
                        if ui.button("导入凭证").outline().clicked() {
                            app.import_auth_backup();
                        }
                    });
                });
            }

            SettingsTab::Plugins => {
                ui.container(card_style(&t)).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.text("UserScript 解析插件（QuickJS 沙箱）").font_semibold();
                        ui.row().gap(6).children(|ui| {
                            if ui.button("从本地安装").outline().small().icon(IconName::Upload).clicked() {
                                ui.show_file_dialog(
                                    "set_plugin_file",
                                    FileDialog::open_file()
                                        .title("选择 .user.js 插件文件")
                                        .filter("UserScript", &["js"]),
                                );
                            }
                            if ui.button("刷新").ghost().small().clicked() {
                                app.load_plugins();
                            }
                        });
                    });

                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.text_input(&mut app.plugin_url_draft)
                            .placeholder("输入远程 .user.js 插件 URL 安装…")
                            .w_fill();
                        if ui
                            .button("远程安装")
                            .primary()
                            .disabled(app.plugin_url_draft.trim().is_empty())
                            .clicked()
                        {
                            let u = app.plugin_url_draft.trim().to_string();
                            app.install_plugin_from_url(u);
                        }
                    });

                    if app.plugins_list.is_empty() {
                        empty_state(ui, IconName::Plug, "暂无已安装插件", "安装后可在解析中心自动匹配站点链接");
                    } else {
                        for p in app.plugins_list.clone() {
                            ui.key(&p.id, |ui| {
                                ui.row()
                                    .w_fill()
                                    .p(12)
                                    .items_center()
                                    .justify_between()
                                    .bg(t.muted)
                                    .rounded(t.radius)
                                    .children(|ui| {
                                        ui.column().gap(3).w(Sizing::FILL).children(|ui| {
                                            ui.row().gap(8).items_center().children(|ui| {
                                                ui.text(&p.name).font_semibold();
                                                ui.badge(format!("v{}", p.version));
                                            });
                                            ui.text(p.matches.join(", "))
                                                .text_size(11)
                                                .muted()
                                                .mono()
                                                .truncate();
                                        });
                                        ui.row().gap(8).items_center().children(|ui| {
                                            let mut en = p.enabled;
                                            let label = if en { "启用" } else { "停用" };
                                            if ui.switch(&mut en, label).changed() {
                                                app.set_plugin_enabled(&p.id, en);
                                            }
                                            if ui.button("删除").ghost().small().clicked() {
                                                app.delete_plugin(&p.id);
                                            }
                                        });
                                    });
                            });
                        }
                    }
                });
            }

            SettingsTab::Storage => {
                ui.container(card_style(&t)).children(|ui| {
                    ui.text("数据库与存储目录").font_semibold();
                    ui.text(format!(
                        "当前数据库目录：{}",
                        app.settings
                            .storage_db_dir_effective
                            .as_deref()
                            .unwrap_or("默认 (~/.yunx-wails)")
                    ))
                    .text_sm()
                    .muted()
                    .mono();
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.text_input(&mut app.migrate_target_dir)
                            .placeholder("选择目标迁移目录…")
                            .w_fill();
                        if ui.button("浏览").outline().clicked() {
                            ui.show_file_dialog(
                                "set_migrate_dir",
                                FileDialog::open_folder().title("选择数据库迁移目录"),
                            );
                        }
                        if ui.button("执行迁移").primary().clicked() {
                            app.migrate_storage_db();
                        }
                    });
                });

                ui.container(card_style(&t)).children(|ui| {
                    ui.text("凭证加密等级").font_semibold();
                    let mut lvl = app.settings.db_encryption_level.clone();
                    if ui.segmented(&mut lvl).children(|g| {
                        g.item("loose".to_string(), "宽松（默认）");
                        g.item("machine".to_string(), "机器绑定");
                    }) {
                        app.settings.db_encryption_level = lvl;
                    }
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.text(format!(
                            "当前生效等级：{}",
                            app.settings
                                .db_encryption_effective_level
                                .as_deref()
                                .unwrap_or("—")
                        ))
                        .text_sm()
                        .muted();
                        if ui.button("应用加密等级").primary().small().clicked() {
                            app.apply_encryption_level();
                        }
                    });
                });

                ui.container(card_style(&t)).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.text("从原版 YunX-Desktop 导入数据").font_semibold();
                            ui.text("只读复制 ~/.yunx-desktop 中的数据库与账号，不修改原版数据")
                                .text_sm()
                                .muted();
                        });
                        if ui.button("检查并导入").outline().clicked() {
                            app.check_legacy_import();
                        }
                    });
                });
            }

            SettingsTab::About => {
                ui.container(card_style(&t)).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.column().gap(4).children(|ui| {
                            ui.text(format!("云析 YunX  v{}", app.version)).text_size(18).font_bold();
                            ui.text("Rust + CPUI 0.4.3 纯原生桌面客户端 · 零 WebView · 系统 Chromium CDP")
                                .text_sm()
                                .muted();
                        });
                        ui.row().gap(8).children(|ui| {
                            if ui.button("检查更新").primary().icon(IconName::Refresh).clicked() {
                                app.check_update();
                            }
                            if ui.button("查看公告").outline().icon(IconName::Bell).clicked() {
                                app.load_announcements();
                                ui.open_dialog("announcements_modal");
                            }
                        });
                    });

                    if let Some(u) = app.update_info.clone() {
                        ui.container(Style::column().w_fill().p(12).gap(4).bg(t.muted).rounded(t.radius)).children(|ui| {
                            ui.text(if u.has_update {
                                format!("发现新版本：{}（当前 {}）", u.latest, u.current)
                            } else {
                                format!("当前已是最新版本（{}）", u.current)
                            })
                            .font_semibold();
                            if !u.notes.is_empty() {
                                ui.text(&u.notes).text_sm().muted();
                            }
                        });
                    }

                    let mut diag = app.settings.diagnostic_mode;
                    if ui.switch(&mut diag, "启用诊断日志模式").changed() {
                        app.settings.diagnostic_mode = diag;
                        app.update_setting("diagnosticMode", if diag { "true" } else { "false" });
                    }
                    let mut dbg = app.settings.download_debug;
                    if ui.switch(&mut dbg, "启用下载分块调试采集").changed() {
                        app.settings.download_debug = dbg;
                        app.update_setting("downloadDebug", if dbg { "true" } else { "false" });
                    }
                });
            }
        }
    });
}
