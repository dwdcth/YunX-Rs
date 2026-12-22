use cpui::{Color, FileDialog, IconName, Sizing, Style, Tone, Ui};
use yunx_downloadd::IfExists;

use crate::app::{DownloadFilter, YunxApp};
use crate::bus::ToastKind;
use crate::theme::{
    card_style, empty_state, fmt_bytes, fmt_remain, fmt_speed, page_header, platform_display,
    stat_card,
};

#[derive(Clone)]
struct MergedRow {
    is_cloud: bool,
    id: i64,
    name: String,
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

pub fn render(app: &mut YunxApp, ui: &mut Ui<'_>) {
    // Poll native file dialog unconditionally every frame
    if let Some(paths) = ui.file_dialog_result("dl_add_file")
        && let Some(first) = paths.first()
    {
        app.normal_dl_input = first.to_string_lossy().into_owned();
    }

    let (active_count, done_count, fail_count, total_speed) = app.download_kpis();
    let aria2_ok = app.aria2_status.found;

    page_header(
        ui,
        "下载管理",
        "统一调度云盘分块下载、aria2-next (HTTP/BT/磁力/Metalink) 与 FTP 任务",
        |ui| {
            if ui.button("新建下载").primary().icon(IconName::Plus).clicked() {
                app.normal_dl_input.clear();
                app.normal_dl_dir = app.default_save_dir();
                ui.open_dialog("add_normal_dl_modal");
            }
            if ui.button("全部暂停").outline().icon(IconName::Pause).clicked() {
                app.pause_all_downloads();
            }
            if ui.button("全部开始").outline().icon(IconName::Play).clicked() {
                app.resume_all_downloads();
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

    // Build merged list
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

    let filtered: Vec<MergedRow> = rows
        .into_iter()
        .filter(|r| match app.download_filter {
            DownloadFilter::All => true,
            DownloadFilter::Active => r.status_group == 1 || r.status_group == 2,
            DownloadFilter::Done => r.status_group == 3,
            DownloadFilter::Failed => r.status_group == 4,
        })
        .collect();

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
                "支持仅移除记录或连同本地文件删除",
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

        // Filter & shutdown toggle bar
        ui.row().w_fill().items_center().justify_between().children(|ui| {
            ui.segmented(&mut app.download_filter).small().children(|g| {
                g.item(DownloadFilter::All, "全部");
                g.item(DownloadFilter::Active, "下载中");
                g.item(DownloadFilter::Done, "已完成");
                g.item(DownloadFilter::Failed, "失败");
            });
            ui.row().gap(10).items_center().children(|ui| {
                let mut sw = app.settings.shutdown_when_downloads_complete;
                if ui.switch(&mut sw, "完成后自动关机").changed() {
                    app.update_setting("shutdownWhenDownloadsComplete", if sw { "true" } else { "false" });
                    app.settings.shutdown_when_downloads_complete = sw;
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
                empty_state(
                    ui,
                    IconName::Download,
                    "当前筛选下没有任务",
                    "可前往「解析中心」添加云盘/视频任务，或点击「新建下载」添加磁力、BT、FTP 任务",
                );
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
                            ui.row().w_fill().items_center().justify_between().gap(10).children(|ui| {
                                ui.row().gap(8).items_center().w(Sizing::FILL).children(|ui| {
                                    ui.badge(&rc.source_tag);
                                    ui.text(&rc.name).font_semibold().truncate();
                                    ui.text(&rc.status_label)
                                        .text_size(11)
                                        .text_color(status_color);
                                });
                                ui.row().gap(4).items_center().children(|ui| {
                                    if rc.status_group == 1 {
                                        if ui.button("暂停").ghost().small().icon(IconName::Pause).clicked() {
                                            app.pause_task(rc.is_cloud, rc.id);
                                        }
                                    } else if rc.status_group == 2 || rc.status_group == 4 {
                                        if ui.button("继续").primary().small().icon(IconName::Play).clicked() {
                                            app.resume_task(rc.is_cloud, rc.id);
                                        }
                                    }
                                    if rc.status_group == 3 && !rc.save_path.is_empty() {
                                        if ui.button("打开").outline().small().clicked() {
                                            let _ = yunx_host::open_file(&rc.save_path);
                                        }
                                        if ui.button("目录").ghost().small().clicked() {
                                            let _ = yunx_host::open_directory(&rc.save_path);
                                        }
                                    }
                                    if rc.is_cloud {
                                        if ui.button("调试").ghost().small().clicked() {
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
                                    }
                                    if ui.button("移除").ghost().small().clicked() {
                                        app.remove_task(rc.is_cloud, rc.id, false);
                                    }
                                    if ui.button("删文件").danger().small().clicked() {
                                        app.remove_task(rc.is_cloud, rc.id, true);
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

                            if !rc.error.is_empty() {
                                ui.text(format!("错误：{}", rc.error))
                                    .text_size(12)
                                    .text_color(danger);
                            }
                        });
                    });
                }
            }
        });
    });

    // Clear completed dialog (supports deleting records only OR records + local files [PR #146])
    ui.dialog("clear_completed_dialog")
        .title("清理已完成任务")
        .children(|ui| {
            ui.text("请选择仅移除列表记录，或同时删除对应的本地已下载文件。")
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

    // Add normal download modal
    ui.dialog("add_normal_dl_modal")
        .title("新建普通下载")
        .children(|ui| {
            ui.text("支持 HTTP/HTTPS、magnet:?、ed2k://、ftp/ftps/sftp、thunder/flashget/qqdl 及本地 .torrent/.metalink")
                .text_sm()
                .muted();
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text_input(&mut app.normal_dl_input)
                    .placeholder("粘贴下载链接或选择本地种子文件…")
                    .w_fill();
                if ui.button("选文件").outline().icon(IconName::Folder).clicked() {
                    ui.show_file_dialog(
                        "dl_add_file",
                        FileDialog::open_file()
                            .title("选择 .torrent 或 .metalink 文件")
                            .filter("种子 / Metalink", &["torrent", "metalink", "meta4"]),
                    );
                }
            });
            ui.text_input(&mut app.normal_dl_dir)
                .placeholder("保存目录（留空使用默认下载目录）")
                .w_fill();
            let mut ssl = app.settings.ignore_ssl_cert;
            if ui
                .switch(&mut ssl, "忽略 SSL/TLS 证书错误（自签名 / 内网 HTTPS / FTPS）")
                .changed()
            {
                app.set_ignore_ssl_cert(ssl);
            }
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog("add_normal_dl_modal");
                }
                if ui
                    .button("提交下载")
                    .primary()
                    .disabled(app.normal_dl_input.trim().is_empty())
                    .clicked()
                {
                    let src = app.normal_dl_input.trim().to_string();
                    let dir = app.normal_dl_dir.trim().to_string();
                    app.submit_normal_download(src, dir, IfExists::Ask);
                    ui.close_dialog("add_normal_dl_modal");
                }
            });
        });

    // File exists conflict modal
    if app.show_conflict_modal {
        app.show_conflict_modal = false;
        ui.open_dialog("dl_conflict_modal");
    }
    ui.dialog("dl_conflict_modal")
        .title("目标文件已存在")
        .children(|ui| {
            ui.text("请选择处理方式").text_sm().muted();
            if let Some(p) = app.pending_normal_conflict.clone() {
                ui.text(&p.existing_path).text_sm().muted().mono();
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("跳过").outline().clicked() {
                        app.pending_normal_conflict = None;
                        ui.close_dialog("dl_conflict_modal");
                    }
                    if ui.button("自动重命名").outline().clicked() {
                        app.submit_normal_download(
                            p.source.clone(),
                            p.save_dir.clone(),
                            IfExists::Rename,
                        );
                        app.pending_normal_conflict = None;
                        ui.close_dialog("dl_conflict_modal");
                    }
                    if ui.button("覆盖").danger().clicked() {
                        app.submit_normal_download(p.source, p.save_dir, IfExists::Overwrite);
                        app.pending_normal_conflict = None;
                        ui.close_dialog("dl_conflict_modal");
                    }
                });
            }
        });

    // Debug modal
    ui.dialog("debug_modal")
        .title("下载任务调试")
        .children(|ui| {
            ui.text("查看分块状态、连接池资源与诊断日志").text_sm().muted();
            ui.column().w(660).gap(10).children(|ui| {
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
                ui.scroll().w_fill().h(170).gap(4).children(|ui| {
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
                ui.scroll().w_fill().h(150).p(8).bg(t.muted).rounded(8).gap(2).children(|ui| {
                    for line in info.logs.iter().rev().take(60) {
                        ui.text(line).text_size(11).mono();
                    }
                });
            } else {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.spinner();
                    ui.text("正在加载调试信息…").muted();
                });
            }
            if !app.debug_export_path.is_empty()
                && ui.button("复制导出路径").link().small().clicked()
            {
                ui.copy_text(&app.debug_export_path);
                app.push_toast("路径已复制", ToastKind::Success);
            }
            });
        });
}
