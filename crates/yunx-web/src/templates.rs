use tera::Tera;

pub fn build_tera() -> Result<Tera, String> {
    let mut tera = Tera::default();
    tera.autoescape_on(vec![".html"]);

    let files: &[(&str, &str)] = &[
        ("base.html", include_str!("../templates/base.html")),
        ("login.html", include_str!("../templates/login.html")),
        ("resolve.html", include_str!("../templates/resolve.html")),
        ("downloads.html", include_str!("../templates/downloads.html")),
        ("drive.html", include_str!("../templates/drive.html")),
        ("video.html", include_str!("../templates/video.html")),
        ("accounts.html", include_str!("../templates/accounts.html")),
        ("settings.html", include_str!("../templates/settings.html")),
        (
            "partials/resolve_result.html",
            include_str!("../templates/partials/resolve_result.html"),
        ),
        (
            "partials/downloads_panel.html",
            include_str!("../templates/partials/downloads_panel.html"),
        ),
        (
            "partials/drive_files.html",
            include_str!("../templates/partials/drive_files.html"),
        ),
        (
            "partials/video_result.html",
            include_str!("../templates/partials/video_result.html"),
        ),
        (
            "partials/accounts_list.html",
            include_str!("../templates/partials/accounts_list.html"),
        ),
        (
            "partials/remote_login_status.html",
            include_str!("../templates/partials/remote_login_status.html"),
        ),
        (
            "partials/dir_picker.html",
            include_str!("../templates/partials/dir_picker.html"),
        ),
        (
            "partials/bookmarks_list.html",
            include_str!("../templates/partials/bookmarks_list.html"),
        ),
    ];

    tera.add_raw_templates(files.iter().copied())
        .map_err(|e| format!("初始化 Tera 模板失败: {e}"))?;
    Ok(tera)
}
