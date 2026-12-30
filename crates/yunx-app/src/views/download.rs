use cpui::{Color, IconName, Sizing, Style, Tone, Ui};

use crate::app::{DownloadFilter, PendingTaskDelete, YunxApp};
use crate::bus::ToastKind;
use crate::theme::{
    card_style, dialog_header, empty_state, fmt_bytes, fmt_remain, fmt_speed, page_header,
    platform_display, stat_card, CLOUD_PLATFORMS,
};

#[derive(Clone)]
pub(crate) struct MergedRow {
    is_cloud: bool,
    id: i64,
    name: String,
    /// 云盘任务的平台 key（失败引导「去登录账号」用；普通任务为引擎名）
    platform: String,
    source_tag: String,
    status_group: u8, // 1=active, 2=paused, 3=done, 4=failed
    status_label: String,
    downloaded: i64,
    total: i64,
    speed: i64,
    remain_ms: i64,
    save_path: String,
    error: String,
}

/// #7：分组排序权重——下载中 → 暂停 → 失败 → 已完成（完成沉底）
fn group_order(g: u8) -> u8 {
    match g {
        1 => 0,
        2 => 1,
        4 => 2,
        _ => 3,
    }
}

/// #10：下载页视图缓存——键=(数据版本, 筛选, 搜索词)，三者未变则整帧复用上一次的
/// 合并/排序/过滤/角标计数结果，渲染帧直接读缓存（免每帧克隆字符串、重复
/// to_lowercase 与全量 sort_by）。行 Vec 采用「本帧借出、帧末归还」模式，
/// 渲染闭包内可自由 `&mut app`（借出后的行是与 app 无借用关系的本地值）。
pub(crate) struct DownloadViewCache {
    /// 首次使用标记（区分「未构建」与「恰好等于默认键」）
    built: bool,
    /// 行已借出未归还（异常路径漏还时下帧自动重建，自愈）
    leased: bool,
    key: (u64, DownloadFilter, String),
    pub(crate) rows: Vec<MergedRow>,
    /// 筛选角标计数：[全部, 下载中(含暂停), 已完成, 失败]
    pub(crate) cnt: [usize; 4],
    /// 测试观测：缓存重建次数
    pub(crate) rebuilds: u32,
}

impl Default for DownloadViewCache {
    fn default() -> Self {
        Self {
            built: false,
            leased: false,
            key: (0, DownloadFilter::All, String::new()),
            rows: Vec::new(),
            cnt: [0; 4],
            rebuilds: 0,
        }
    }
}

impl DownloadViewCache {
    pub(crate) fn clear(&mut self) {
        self.built = false;
        self.leased = false;
        self.key.2.clear();
        self.rows.clear();
        self.rows.shrink_to_fit();
        self.cnt = [0; 4];
    }
}

/// #10：键未命中（数据版本 / 筛选 / 搜索词任一变化）时重建合并行缓存。
/// 构建逻辑与旧「每帧现算」完全一致：合并云盘 + 普通任务 → 智能排序 →
/// 角标计数 → 筛选 + 任务名模糊搜索。
fn rebuild(app: &mut YunxApp, search: String) {
    let mut rows: Vec<MergedRow> = Vec::new();
    for c in &app.cloud_tasks {
        let group = match c.status {
            1 | 0 => 1,
            2 => 2,
            3 => 3,
            _ => 4,
        };
        let label = if !c.status_text.is_empty() {
            c.status_text.clone()
        } else {
            match group {
                1 => "下载中",
                2 => "已暂停",
                3 => "已完成",
                _ => "失败",
            }
            .to_string()
        };
        rows.push(MergedRow {
            is_cloud: true,
            id: c.task_id,
            name: c.file_name.clone(),
            platform: c.platform.to_lowercase(),
            source_tag: platform_display(&c.platform).to_string(),
            status_group: group,
            status_label: label,
            downloaded: c.downloaded,
            total: c.total,
            speed: c.speed,
            remain_ms: c.remain_millis,
            save_path: c.save_path.clone().unwrap_or_default(),
            error: c.error.clone().unwrap_or_default(),
        });
    }
    for n in &app.normal_tasks {
        let group = match n.status.as_str() {
            "active" | "pending" | "queued" => 1,
            "paused" => 2,
            "done" | "completed" => 3,
            _ => 4,
        };
        let label = match n.status.as_str() {
            "active" => "下载中",
            "pending" | "queued" => "等待中",
            "paused" => "已暂停",
            "done" | "completed" => "已完成",
            _ => "失败",
        }
        .to_string();
        rows.push(MergedRow {
            is_cloud: false,
            id: n.id,
            name: if n.name.is_empty() {
                n.url.clone()
            } else {
                n.name.clone()
            },
            platform: n.engine.to_lowercase(),
            source_tag: if n.engine.is_empty() {
                "普通".to_string()
            } else {
                n.engine.clone()
            },
            status_group: group,
            status_label: label,
            downloaded: n.downloaded,
            total: n.size,
            speed: n.speed,
            remain_ms: if n.speed > 0 && n.size > n.downloaded {
                ((n.size - n.downloaded) * 1000) / n.speed
            } else {
                0
            },
            save_path: n.save_path.clone(),
            error: n.err.clone(),
        });
    }

    // #7：智能排序（下载中 → 暂停 → 失败 → 已完成，同组内 ID 倒序），云盘与普通任务统一生效
    rows.sort_by(|a, b| {
        group_order(a.status_group)
            .cmp(&group_order(b.status_group))
            .then(b.id.cmp(&a.id))
    });

    // #7：筛选角标真实计数（与筛选谓词一致：「下载中」含等待/暂停恢复前的活动态）
    let cnt_all = rows.len();
    let cnt_active = rows
        .iter()
        .filter(|r| matches!(r.status_group, 1 | 2))
        .count();
    let cnt_done = rows.iter().filter(|r| r.status_group == 3).count();
    let cnt_failed = rows.iter().filter(|r| r.status_group == 4).count();

    // #7：任务名模糊搜索（两类列表共用）
    let filter = app.download_filter;
    let filtered: Vec<MergedRow> = rows
        .into_iter()
        .filter(|r| match filter {
            DownloadFilter::All => true,
            DownloadFilter::Active => r.status_group == 1 || r.status_group == 2,
            DownloadFilter::Done => r.status_group == 3,
            DownloadFilter::Failed => r.status_group == 4,
        })
        .filter(|r| search.is_empty() || r.name.to_lowercase().contains(&search))
        .collect();

    let c = &mut app.dl_view_cache;
    c.rows = filtered;
    c.cnt = [cnt_all, cnt_active, cnt_done, cnt_failed];
    c.built = true;
    c.rebuilds += 1;
}

/// #10：取本帧渲染行（含筛选角标计数）。键命中则零重建直接复用；
/// 行 Vec 为缓存借出，帧末必须调用 [`return_rows`] 归还。
pub(crate) fn take_rows(app: &mut YunxApp) -> (Vec<MergedRow>, [usize; 4]) {
    let search = app.download_search.trim().to_lowercase();
    let key = (app.downloads_cache_version, app.download_filter, search.clone());
    let cache = &app.dl_view_cache;
    if !cache.built || cache.leased || cache.key != key {
        rebuild(app, search);
        app.dl_view_cache.key = key;
    }
    app.dl_view_cache.leased = true;
    let rows = std::mem::take(&mut app.dl_view_cache.rows);
    (rows, app.dl_view_cache.cnt)
}

/// #10：归还本帧借出的渲染行（O(1) 指针交接，无克隆）
pub(crate) fn return_rows(app: &mut YunxApp, rows: Vec<MergedRow>) {
    app.dl_view_cache.rows = rows;
    app.dl_view_cache.leased = false;
}

/// #6-桌面：全局限速快捷档位（MB/s；0 = 不限）
const SPEED_PRESETS: [(f64, &str); 4] = [(0.0, "不限"), (2.0, "2M"), (5.0, "5M"), (10.0, "10M")];

/// #6-桌面：限速状态文案（字节/秒 → 用户可读）。`limit_bps <= 0` 视为不限速；
/// 非整 MB 的自定义值保留一位小数。
pub(crate) fn speed_limit_status_text(limit_bps: i64) -> String {
    if limit_bps <= 0 {
        return "限速：不限".to_string();
    }
    let mb = limit_bps as f64 / 1_048_576.0;
    if (mb - mb.round()).abs() < 1e-6 {
        format!("限速：{mb:.0} MB/s")
    } else {
        format!("限速：{mb:.1} MB/s")
    }
}

/// #6-桌面：档位命中判断——返回当前限速命中的预设 MB 值（`Some(0.0)` = 不限档）；
/// 限速为档位外自定义值时返回 `None`（UI 显示「自定义」态，无档位高亮）。
/// 容差 ±0.01 MB（仅吸收 MB/s 输入的浮点换算误差）：过宽会把 2.4/5.4 MB/s 这类
/// 自定义值误判成命中档位并锁死按钮，丢失「自定义」徽章。
pub(crate) fn speed_limit_preset_hit(limit_bps: i64) -> Option<f64> {
    if limit_bps <= 0 {
        return Some(0.0);
    }
    let mb = limit_bps as f64 / 1_048_576.0;
    SPEED_PRESETS
        .iter()
        .map(|&(preset_mb, _)| preset_mb)
        .find(|&p| p > 0.0 && (p - mb).abs() < 0.01)
}

pub fn render(app: &mut YunxApp, ui: &mut Ui<'_>) {
    let (active_count, done_count, fail_count, total_speed) = app.download_kpis();
    let aria2_ok = app.aria2_status.found;

    page_header(
        ui,
        "下载管理",
        "统一调度云盘分块下载、aria2-next (HTTP/BT/磁力/Metalink) 与 FTP 任务",
        |ui| {
            if ui.button("新建下载").primary().icon(IconName::Plus).clicked() {
                // 弹窗本体在 views/modals.rs 全局声明（任意页面 Cmd+N 亦可唤起）
                app.prepare_add_download();
                ui.open_dialog("add_normal_dl_modal");
            }
            if ui.button("全部暂停").outline().icon(IconName::Pause).clicked() {
                app.pause_all_downloads();
            }
            if ui.button("全部开始").outline().icon(IconName::Play).clicked() {
                app.resume_all_downloads();
            }
            if fail_count > 0
                && ui
                    .button(format!("重试失败 ({fail_count})"))
                    .outline()
                    .icon(IconName::Refresh)
                    .clicked()
            {
                app.retry_failed_downloads();
            }
            if ui.button("清理已完成").ghost().icon(IconName::Trash).clicked() {
                ui.open_dialog("clear_completed_dialog");
            }
        },
    );

    let t = ui.theme();
    let accent = t.accent;
    let success = t.success;
    let warning = t.warning;
    let danger = t.danger;

    // #10：合并/排序/过滤整帧缓存——键=(数据版本, 筛选, 搜索词)未变则复用上次结果；
    // 行 Vec 本帧借出（渲染闭包内可自由 &mut app），帧末归还
    let (filtered, [cnt_all, cnt_active, cnt_done, cnt_failed]) = take_rows(app);
    let has_search = !app.download_search.trim().is_empty();

    ui.scroll().w_fill().h_fill().p(24).gap(14).children(|ui| {
        // 4 KPI stat cards
        let speed_sub = if app.merge_percent > 0 && app.merge_percent < 100 {
            format!("混流合并 {}%", app.merge_percent)
        } else {
            "多线程并发中".to_string()
        };
        ui.row().w_fill().gap(12).children(|ui| {
            stat_card(
                ui,
                IconName::Zap,
                "实时总速度",
                &fmt_speed(total_speed),
                &speed_sub,
                Tone::Accent,
            );
            stat_card(
                ui,
                IconName::Download,
                "进行中任务",
                &active_count.to_string(),
                &format!("已完成 {done_count} · 失败 {fail_count}"),
                Tone::Warning,
            );
            stat_card(
                ui,
                IconName::Check,
                "已完成任务",
                &done_count.to_string(),
                "删除任务时可选择是否连同本地文件",
                Tone::Success,
            );
            stat_card(
                ui,
                IconName::Cpu,
                "aria2 引擎",
                if app.aria2_status.running {
                    "运行中"
                } else if aria2_ok {
                    "就绪"
                } else {
                    "未找到"
                },
                if !app.aria2_status.version.is_empty() {
                    &app.aria2_status.version
                } else if aria2_ok {
                    "按需自动拉起"
                } else {
                    "请在设置中配置路径"
                },
                if aria2_ok { Tone::Success } else { Tone::Danger },
            );
        });

        // Filter & shutdown toggle bar（#7：真实计数角标 + 任务名搜索）
        ui.row().w_fill().items_center().justify_between().children(|ui| {
            ui.segmented(&mut app.download_filter).small().children(|g| {
                g.item(DownloadFilter::All, format!("全部 ({cnt_all})"));
                g.item(DownloadFilter::Active, format!("下载中 ({cnt_active})"));
                g.item(DownloadFilter::Done, format!("已完成 ({cnt_done})"));
                g.item(DownloadFilter::Failed, format!("失败 ({cnt_failed})"));
            });
            ui.row().gap(10).items_center().children(|ui| {
                ui.container(Style::row().w(190)).children(|ui| {
                    let r = ui
                        .text_input(&mut app.download_search)
                        .placeholder("搜索任务名…")
                        .small()
                        .clearable()
                        .w_fill()
                        .response();
                    if r.focused() {
                        app.text_editing = true;
                    }
                });
                let mut sw = app.settings.shutdown_when_downloads_complete;
                if ui.switch(&mut sw, "完成后自动关机").changed() {
                    app.update_setting("shutdownWhenDownloadsComplete", if sw { "true" } else { "false" });
                    app.settings.shutdown_when_downloads_complete = sw;
                }
            });
        });

        // #6-桌面：紧凑限速快捷条——与设置页「全局限速」同一通道（apply_speed_limit_mb
        // 写 downloadSpeedLimit + reapply_aria2_options + 云盘引擎即时生效，并同步
        // speed_limit_draft 防设置页输入框显示漂移）；档位外自定义值显示「自定义」态
        let limit_bps = app.settings.download_speed_limit;
        let preset_hit = speed_limit_preset_hit(limit_bps);
        ui.row().w_fill().items_center().gap(10).children(|ui| {
            ui.text(speed_limit_status_text(limit_bps))
                .text_size(12)
                .muted()
                .mono();
            if limit_bps > 0 && preset_hit.is_none() {
                ui.badge("自定义");
            }
            ui.row().gap(4).items_center().children(|ui| {
                for &(mb, label) in SPEED_PRESETS.iter() {
                    // 档位标签为静态常量，ui.key 直接复用（稳定 key，免每帧克隆）
                    let hit = preset_hit.is_some_and(|p| (p - mb).abs() < 1e-9);
                    ui.key(label, |ui| {
                        if hit {
                            // 命中档位：accent 高亮并禁用（重复提交同值无意义）
                            ui.button(label).primary().small().disabled(true);
                        } else if ui.button(label).ghost().small().clicked() {
                            app.apply_speed_limit_mb(mb);
                        }
                    });
                }
            });
        });

        // Batch folder download progress bars
        if !app.batches.is_empty() {
            ui.container(card_style(&t)).children(|ui| {
                ui.text("整夹下载队列").font_semibold();
                for (i, b) in app.batches.iter().enumerate() {
                    let frac = if b.total > 0 {
                        (b.done as f64 / b.total as f64).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    ui.key(i, |ui| {
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.row().w_fill().justify_between().children(|ui| {
                                ui.text(&b.title).text_sm().font_medium().truncate();
                                ui.text(format!(
                                    "{}/{} 失败 {}",
                                    b.done, b.total, b.failed
                                ))
                                .text_sm()
                                .muted()
                                .mono();
                            });
                            ui.progress(frac);
                        });
                    });
                }
            });
        }

        // Task cards list
        ui.container(card_style(&t)).children(|ui| {
            if filtered.is_empty() {
                ui.column().w_fill().gap(10).items_center().children(|ui| {
                    empty_state(
                        ui,
                        IconName::Download,
                        if !has_search {
                            "当前筛选下没有任务"
                        } else {
                            "没有匹配搜索的任务"
                        },
                        "可前往「解析中心」添加云盘/视频任务，或点击「新建下载」添加磁力、BT、FTP 任务",
                    );
                    if has_search {
                        if ui.button("清空搜索").outline().small().clicked() {
                            app.download_search.clear();
                        }
                    } else if app.download_filter != DownloadFilter::All && cnt_all > 0 {
                        if ui.button("查看全部任务").outline().small().clicked() {
                            app.download_filter = DownloadFilter::All;
                        }
                    }
                });
            } else {
                for (idx, r) in filtered.iter().enumerate() {
                    let frac = if r.total > 0 {
                        (r.downloaded as f64 / r.total as f64).clamp(0.0, 1.0)
                    } else if r.status_group == 3 {
                        1.0
                    } else {
                        0.0
                    };
                    let status_color: Color = match r.status_group {
                        1 => accent,
                        2 => warning,
                        3 => success,
                        _ => danger,
                    };
                    let rc = r.clone();
                    ui.key((rc.is_cloud, rc.id, idx), |ui| {
                        ui.container(
                            Style::column()
                                .w_fill()
                                .p(13)
                                .gap(8)
                                .bg(t.muted.alpha(0.55))
                                .border(1, t.border)
                                .rounded(t.radius),
                        )
                        .children(|ui| {
                            // 主行：名称 + 高频动作（#9：合并「移除/删文件」为「删除」+ 二次确认 #4）
                            ui.row().w_fill().items_center().justify_between().gap(10).children(|ui| {
                                ui.row().gap(8).items_center().w(Sizing::FILL).children(|ui| {
                                    ui.badge(&rc.source_tag);
                                    ui.text(&rc.name).font_semibold().truncate();
                                    ui.text(&rc.status_label)
                                        .text_size(11)
                                        .text_color(status_color);
                                });
                                ui.row().gap(4).items_center().children(|ui| {
                                    match rc.status_group {
                                        1 => {
                                            if ui.button("暂停").ghost().small().icon(IconName::Pause).clicked() {
                                                app.pause_task(rc.is_cloud, rc.id);
                                            }
                                        }
                                        2 => {
                                            if ui.button("继续").primary().small().icon(IconName::Play).clicked() {
                                                app.resume_task(rc.is_cloud, rc.id);
                                            }
                                        }
                                        // #7：失败任务一键重试（云盘 download_resume / 普通 resume 内置重提语义）
                                        4 => {
                                            if ui.button("重试").primary().small().icon(IconName::Play).clicked() {
                                                app.resume_task(rc.is_cloud, rc.id);
                                            }
                                        }
                                        _ => {}
                                    }
                                    if rc.status_group == 3 && !rc.save_path.is_empty() {
                                        if ui.button("打开").outline().small().clicked() {
                                            let _ = yunx_host::open_file(&rc.save_path);
                                        }
                                        if ui.button("目录").ghost().small().clicked() {
                                            let _ = yunx_host::open_directory(&rc.save_path);
                                        }
                                    }
                                    if ui.button("删除").danger().small().icon(IconName::Trash).clicked() {
                                        app.pending_task_delete = Some(PendingTaskDelete {
                                            is_cloud: rc.is_cloud,
                                            id: rc.id,
                                            name: rc.name.clone(),
                                            save_path: rc.save_path.clone(),
                                        });
                                        ui.open_dialog("delete_task_confirm");
                                    }
                                });
                            });

                            ui.progress(frac);

                            ui.row().w_fill().items_center().justify_between().children(|ui| {
                                ui.text(format!(
                                    "{} / {} ({:.1}%)",
                                    fmt_bytes(rc.downloaded),
                                    if rc.total > 0 {
                                        fmt_bytes(rc.total)
                                    } else {
                                        "—".to_string()
                                    },
                                    frac * 100.0
                                ))
                                .text_size(12)
                                .muted()
                                .mono();
                                ui.row().gap(12).children(|ui| {
                                    if rc.speed > 0 {
                                        ui.text(fmt_speed(rc.speed))
                                            .text_size(12)
                                            .text_color(accent)
                                            .mono();
                                        ui.text(format!("剩余 {}", fmt_remain(rc.remain_ms)))
                                            .text_size(12)
                                            .muted()
                                            .mono();
                                    }
                                });
                            });

                            // #9：完成任务展示灰色截断保存路径
                            if rc.status_group == 3 && !rc.save_path.is_empty() {
                                ui.text(&rc.save_path)
                                    .text_size(11)
                                    .muted()
                                    .mono()
                                    .truncate();
                            }

                            // #10：错误行 + 复制错误 + 关键词快捷引导
                            if !rc.error.is_empty() {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.text(format!("错误：{}", rc.error))
                                        .text_size(12)
                                        .text_color(danger)
                                        .truncate();
                                    if ui.button("复制错误").ghost().small().icon(IconName::Copy).clicked() {
                                        ui.copy_text(&rc.error);
                                        app.push_toast("错误信息已复制", ToastKind::Success);
                                    }
                                });
                                let el = rc.error.to_lowercase();
                                let show_ssl_fix = (el.contains("ssl") || rc.error.contains("证书"))
                                    && !app.settings.ignore_ssl_cert;
                                let show_login_fix = el.contains("401")
                                    || el.contains("登录")
                                    || el.contains("cookie")
                                    || el.contains("凭证");
                                let show_aria2_fix = el.contains("aria2")
                                    && (el.contains("未找到")
                                        || el.contains("找不到")
                                        || el.contains("not found"));
                                if show_ssl_fix || show_login_fix || show_aria2_fix {
                                    ui.flow().gap(8).children(|ui| {
                                        if show_ssl_fix
                                            && ui
                                                .button("忽略证书错误并重试")
                                                .outline()
                                                .small()
                                                .clicked()
                                        {
                                            app.set_ignore_ssl_cert(true);
                                            app.resume_task(rc.is_cloud, rc.id);
                                        }
                                        if show_login_fix
                                            && ui.button("去登录账号").outline().small().clicked()
                                        {
                                            if rc.is_cloud
                                                && CLOUD_PLATFORMS
                                                    .iter()
                                                    .any(|p| p.key == rc.platform)
                                            {
                                                app.open_login_modal(&rc.platform, false, true);
                                                ui.open_dialog("login_modal");
                                            } else {
                                                app.active_tab = crate::app::Tab::Settings;
                                                app.settings_tab =
                                                    crate::app::SettingsTab::Accounts;
                                            }
                                        }
                                        if show_aria2_fix
                                            && ui
                                                .button("去设置 aria2 路径")
                                                .outline()
                                                .small()
                                                .clicked()
                                        {
                                            app.active_tab = crate::app::Tab::Settings;
                                            app.settings_tab = crate::app::SettingsTab::Download;
                                        }
                                    });
                                }
                            }

                            // #9：次要动作下沉到独立行，不挤压文件名（调试仅在调试模式或失败时显示）
                            // 轨道C：已完成任务次要行补「复制路径」（云盘与普通任务统一，ui.copy_text + Toast）
                            if rc.is_cloud {
                                let show_debug = app.settings.download_debug || rc.status_group == 4;
                                if show_debug || rc.status_group == 3 {
                                    ui.row().w_fill().gap(4).children(|ui| {
                                        if show_debug
                                            && ui.button("调试").ghost().small().clicked()
                                        {
                                            app.open_debug_modal(rc.id);
                                            ui.open_dialog("debug_modal");
                                        }
                                        if ui.button("链接").ghost().small().clicked() {
                                            app.copy_task_link(rc.id);
                                        }
                                        if rc.status_group == 3
                                            && ui.button("重下").ghost().small().clicked()
                                        {
                                            app.redownload_cloud_task(rc.id);
                                        }
                                        if rc.status_group == 3
                                            && !rc.save_path.is_empty()
                                            && ui
                                                .button("复制路径")
                                                .ghost()
                                                .small()
                                                .icon(IconName::Copy)
                                                .clicked()
                                        {
                                            ui.copy_text(&rc.save_path);
                                            app.push_toast("路径已复制", ToastKind::Success);
                                        }
                                    });
                                }
                            } else if rc.status_group == 3 && !rc.save_path.is_empty() {
                                ui.row().w_fill().gap(4).children(|ui| {
                                    if ui
                                        .button("复制路径")
                                        .ghost()
                                        .small()
                                        .icon(IconName::Copy)
                                        .clicked()
                                    {
                                        ui.copy_text(&rc.save_path);
                                        app.push_toast("路径已复制", ToastKind::Success);
                                    }
                                });
                            }
                        });
                    });
                }
            }
        });
    });

    // #10：归还本帧借出的缓存行（后续弹窗渲染可正常 &mut app）
    return_rows(app, filtered);

    // Clear completed dialog (supports deleting records only OR records + local files [PR #146])
    ui.dialog("clear_completed_dialog").children(|ui| {
        dialog_header(ui, "清理已完成任务", "clear_completed_dialog");
        ui.text("请选择仅移除列表记录，或同时删除对应的本地已下载文件（不可恢复）。")
            .text_sm()
            .muted();
        ui.row().w_fill().justify_end().gap(8).children(|ui| {
            if ui.button("取消").outline().clicked() {
                ui.close_dialog("clear_completed_dialog");
            }
            if ui.button("仅移除记录").outline().clicked() {
                app.remove_completed_downloads(false);
                ui.close_dialog("clear_completed_dialog");
            }
            if ui.button("移除并删文件").danger().clicked() {
                app.remove_completed_downloads(true);
                ui.close_dialog("clear_completed_dialog");
            }
        });
    });

    // Debug sheet (use ui.sheet to avoid 512px fixed ui.dialog clipping)
    ui.sheet("debug_modal").size(680.0).children(|ui| {
        dialog_header(ui, "下载任务调试", "debug_modal");
        ui.text("查看分块状态、连接池资源与诊断日志").text_sm().muted();
        ui.column().w_fill().h_fill().gap(10).children(|ui| {
            if let Some(info) = app.debug_info.clone() {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text(format!(
                        "#{} {}  ·  引擎 {}  ·  分块 {}",
                        info.task.id, info.task.file_name, info.task.engine, info.task.chunk_count
                    ))
                    .font_semibold()
                    .truncate();
                    if ui.button("导出诊断报告").outline().small().clicked() {
                        app.export_debug_report(info.task.id);
                    }
                });
                ui.row().w_fill().gap(10).children(|ui| {
                    ui.container(Style::row().w_fill().p(10).bg(t.muted).rounded(8)).children(|ui| {
                        ui.text(format!(
                            "并发 {}/{} · 活动 {} · 堆内存 {}/{} MB · 线程池 {}/{}",
                            info.resources.inflight_used,
                            info.resources.inflight_cap,
                            info.resources.active_tasks,
                            info.resources.heap_used / (1024 * 1024),
                            info.resources.heap_max / (1024 * 1024),
                            info.resources.pool_active,
                            info.resources.pool_size,
                        ))
                        .text_size(12)
                        .mono();
                    });
                });
                ui.scroll().w_fill().h(190).gap(4).children(|ui| {
                    for (i, ch) in info.chunks.iter().enumerate() {
                        let key = ch.key.clone();
                        let tid = info.task.id;
                        ui.key(i, |ui| {
                            ui.row()
                                .w_fill()
                                .px(8)
                                .py(4)
                                .justify_between()
                                .items_center()
                                .bg(t.muted.alpha(0.5))
                                .rounded(6)
                                .children(|ui| {
                                    ui.text(format!(
                                        "[{}] {} / {} · {} · 空闲 {}ms · 抢占 {}",
                                        ch.worker,
                                        fmt_bytes(ch.received),
                                        fmt_bytes(ch.size),
                                        fmt_speed(ch.bps),
                                        ch.idle_ms,
                                        ch.preempt_count
                                    ))
                                    .text_size(11)
                                    .mono();
                                    if ui.button("抢占").ghost().small().clicked() {
                                        app.preempt_debug_chunk(tid, &key);
                                    }
                                });
                        });
                    }
                });
                ui.text(format!("最近日志（共 {} 条）", info.log_total)).text_sm().font_semibold();
                ui.scroll().w_fill().h_fill().p(8).bg(t.muted).rounded(8).gap(2).children(|ui| {
                    for line in info.logs.iter().rev().take(60) {
                        ui.text(line).text_size(11).mono();
                    }
                });
            } else {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.spinner();
                    ui.text("正在加载调试信息…").muted();
                });
                ui.spacer();
            }
            ui.row().w_fill().justify_between().items_center().gap(8).children(|ui| {
                if !app.debug_export_path.is_empty() {
                    if ui.button("复制导出路径").link().small().clicked() {
                        ui.copy_text(&app.debug_export_path);
                        app.push_toast("路径已复制", ToastKind::Success);
                    }
                } else {
                    ui.text("");
                }
                if ui.button("关闭").outline().clicked() {
                    ui.close_dialog("debug_modal");
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunx_core::DownloadTask;
    use yunx_downloadd::Task as NormalTask;

    /// 桩数据：1 个云盘进行中 + 1 个云盘已完成 + 1 个普通失败任务
    fn demo_app_with_tasks() -> YunxApp {
        let mut app = YunxApp::base_empty();
        app.cloud_tasks = vec![
            DownloadTask {
                task_id: 1,
                file_name: "Report.PDF".into(),
                status: 1,
                total: 100,
                downloaded: 40,
                speed: 5,
                platform: "quark".into(),
                ..Default::default()
            },
            DownloadTask {
                task_id: 2,
                file_name: "done-file.zip".into(),
                status: 3,
                total: 10,
                downloaded: 10,
                platform: "github".into(),
                ..Default::default()
            },
        ];
        app.normal_tasks = vec![NormalTask {
            id: 9,
            engine: "aria2".into(),
            name: "ISO".into(),
            status: "error".into(),
            err: "boom".into(),
            ..Default::default()
        }];
        app
    }

    /// #10：同键两次构建零重算
    #[test]
    fn same_key_reuses_cache_without_rebuild() {
        let mut app = demo_app_with_tasks();
        let (rows, cnt) = take_rows(&mut app);
        assert_eq!(app.dl_view_cache.rebuilds, 1, "首次取行应构建一次");
        assert_eq!(rows.len(), 3, "默认筛选 All 应包含全部任务");
        assert_eq!(cnt, [3, 1, 1, 1], "角标计数应为 [全部/下载中/已完成/失败]");
        return_rows(&mut app, rows);

        // 同键第二次取行：零重算，行与计数原样复用
        let (rows2, cnt2) = take_rows(&mut app);
        assert_eq!(app.dl_view_cache.rebuilds, 1, "键未变化不应重建");
        assert_eq!(rows2.len(), 3);
        assert_eq!(cnt2, cnt);
        return_rows(&mut app, rows2);
    }

    /// #10：数据版本变化后重建
    #[test]
    fn data_version_change_triggers_rebuild() {
        let mut app = demo_app_with_tasks();
        let (rows, _) = take_rows(&mut app);
        return_rows(&mut app, rows);
        // 模拟 DownloadsLoaded 摘要变化后递增数据版本
        app.cloud_tasks[0].downloaded = 60;
        app.downloads_cache_version += 1;
        let (rows2, _) = take_rows(&mut app);
        assert_eq!(app.dl_view_cache.rebuilds, 2, "数据版本变化后应重建");
        assert_eq!(rows2[0].downloaded, 60, "重建后应反映新进度");
        return_rows(&mut app, rows2);
    }

    /// #10：搜索词 / 筛选变化后重建，且过滤结果正确
    #[test]
    fn search_and_filter_change_trigger_rebuild_and_filter() {
        let mut app = demo_app_with_tasks();
        let (rows, _) = take_rows(&mut app);
        return_rows(&mut app, rows);
        // 搜索词变化：大小写不敏感模糊匹配
        app.download_search = "report".into();
        let (rows2, _) = take_rows(&mut app);
        assert_eq!(app.dl_view_cache.rebuilds, 2, "搜索词变化后应重建");
        assert_eq!(rows2.len(), 1, "搜索应只命中 Report.PDF");
        assert_eq!(rows2[0].name, "Report.PDF");
        return_rows(&mut app, rows2);
        // 筛选变化（先清搜索，筛选与搜索为 AND 关系）：Failed 只剩普通失败任务
        app.download_search.clear();
        app.download_filter = DownloadFilter::Failed;
        let (rows3, _) = take_rows(&mut app);
        assert_eq!(app.dl_view_cache.rebuilds, 3, "筛选变化后应重建");
        assert_eq!(rows3.len(), 1);
        assert_eq!(rows3[0].id, 9);
        return_rows(&mut app, rows3);
    }

    /// #6-桌面：限速状态文案换算（0 → 不限；整 MB 无小数；自定义值保留一位小数）
    #[test]
    fn speed_limit_status_text_conversion() {
        assert_eq!(speed_limit_status_text(0), "限速：不限");
        assert_eq!(speed_limit_status_text(-1), "限速：不限");
        assert_eq!(speed_limit_status_text(2 * 1_048_576), "限速：2 MB/s");
        assert_eq!(speed_limit_status_text(10 * 1_048_576), "限速：10 MB/s");
        // 2.5 MB（2_621_440 B）自定义值保留一位小数
        assert_eq!(speed_limit_status_text(2_621_440), "限速：2.5 MB/s");
    }

    /// #6-桌面：档位命中判断（不限/2M/5M/10M 精确命中；±0.01 MB 仅吸收浮点换算误差）
    #[test]
    fn speed_limit_preset_hit_matching() {
        assert_eq!(speed_limit_preset_hit(0), Some(0.0));
        assert_eq!(speed_limit_preset_hit(2 * 1_048_576), Some(2.0));
        assert_eq!(speed_limit_preset_hit(5 * 1_048_576), Some(5.0));
        assert_eq!(speed_limit_preset_hit(10 * 1_048_576), Some(10.0));
        // 7 MB 不在任何档位 → 自定义态（无高亮）
        assert_eq!(speed_limit_preset_hit(7 * 1_048_576), None);
        // 2.4 MB / 5.4 MB 是用户自定义值：不得误命中 2M/5M（容差收紧后为自定义态）
        assert_eq!(speed_limit_preset_hit((2.4 * 1_048_576.0) as i64), None);
        assert_eq!(speed_limit_preset_hit((5.4 * 1_048_576.0) as i64), None);
        // 精确档位的浮点换算误差（1.9999999 MB ≈ 2M）仍应命中
        assert_eq!(speed_limit_preset_hit(2 * 1_048_576 - 8), Some(2.0));
    }
}
