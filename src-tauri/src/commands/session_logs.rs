use std::io::BufRead;
use std::path::Path;
use std::time::UNIX_EPOCH;

use tauri::State;

use crate::error::{locked, AppError, AppResult};
use crate::models::{ManualSessionLogStatus, SessionLog, SessionLogDetail, SessionLogRecording};
use crate::state::AppState;

// ── 会话日志索引（阶段 A）────────────────────────────────────────
//
// `.cast` 文件是唯一事实源；这里只负责扫描 recordings 目录、把元数据落库，
// 列表 / 详情都从 DB 索引读。Tauri command 与 headless server 共用 `*_impl`，
// 避免两条适配器各自解析一次导致行为分叉（R4 / INV-4）。

const TIMESTAMP_SUFFIX_LEN: usize = 16; // "_YYYYmmdd_HHMMSS"

fn is_timestamp_suffix(suffix: &str) -> bool {
    let bytes = suffix.as_bytes();
    bytes.len() == TIMESTAMP_SUFFIX_LEN
        && bytes[0] == b'_'
        && bytes[1..9].iter().all(u8::is_ascii_digit)
        && bytes[9] == b'_'
        && bytes[10..16].iter().all(u8::is_ascii_digit)
}

/// 文件名 stem 去掉末尾 `_YYYYmmdd_HHMMSS` 后的头部；只认严格时间戳后缀。
fn stem_head(stem: &str) -> &str {
    stem.len()
        .checked_sub(TIMESTAMP_SUFFIX_LEN)
        .filter(|idx| stem.is_char_boundary(*idx))
        .filter(|idx| is_timestamp_suffix(&stem[*idx..]))
        .map(|idx| &stem[..idx])
        .filter(|head| !head.is_empty())
        .unwrap_or(stem)
}

/// stem 头部若形如脱敏后的 IPv4（文件名净化把 `.` 一对一换成 `_`），
/// 主机列还原点分十进制；其余沿用 `_`→空格 的展示标题。
fn host_name_from_stem(stem: &str, file_name: &str) -> String {
    let head = stem_head(stem);
    let parts: Vec<&str> = head.split('_').collect();
    let is_ipv4 = parts.len() == 4
        && parts
            .iter()
            .all(|p| p.len() <= 3 && !p.is_empty() && p.parse::<u8>().is_ok());
    if is_ipv4 {
        return parts.join(".");
    }
    title_from_stem(stem, file_name)
}

/// 展示标题：stem 去时间戳后把 `_` 换成空格。
fn title_from_stem(stem: &str, file_name: &str) -> String {
    let base = stem_head(stem);
    let title = base.replace('_', " ").trim().to_string();
    if title.is_empty() {
        file_name.to_string()
    } else {
        title
    }
}

#[derive(Default)]
struct CastStats {
    header_timestamp: Option<i64>,
    event_count: i64,
    last_elapsed: f64,
}

/// 逐行读取 asciicast v2。坏行 / 非 UTF-8 行直接跳过——一个损坏的 cast 不该
/// 让整个「日志」页打不开。文件打不开时返回空统计，调用方继续处理下一个文件。
fn read_cast_stats(path: &Path) -> CastStats {
    let Ok(file) = std::fs::File::open(path) else {
        return CastStats::default();
    };
    let lines = std::io::BufReader::new(file).lines();

    let mut stats = CastStats::default();
    let mut first_content_line = true;
    for line in lines {
        let Ok(line) = line else {
            // 非 UTF-8 行（比如被其它工具写坏）同样跳过。
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if first_content_line {
            first_content_line = false;
            // header 是 JSON object；即便解析失败也不影响事件统计。
            stats.header_timestamp = value.get("timestamp").and_then(|v| v.as_i64());
            continue;
        }
        let Some(event) = value.as_array() else {
            continue;
        };
        if event.len() < 3 {
            continue;
        }
        if let Some(elapsed) = event[0].as_f64() {
            stats.last_elapsed = elapsed;
        }
        if event[1].as_str() == Some("o") {
            stats.event_count += 1;
        }
    }
    stats
}

fn mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// 从 recordings 目录里的单个 `.cast` 文件构造索引行。
/// 文件读不到（不存在 / 元数据失败）返回 None，扫描与"停止录制"共用同一逻辑。
pub(crate) fn cast_log_from_file(dir: &Path, filename: &str) -> Option<SessionLog> {
    let path = dir.join(filename);
    let size_bytes = std::fs::metadata(&path).ok()?.len() as i64;
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename);
    let title = title_from_stem(stem, filename);
    let stats = read_cast_stats(&path);
    let started_at = stats
        .header_timestamp
        .map(|timestamp| timestamp.saturating_mul(1000))
        .unwrap_or_else(|| mtime_ms(&path));
    let duration_ms = (stats.last_elapsed.max(0.0) * 1000.0) as i64;

    Some(SessionLog {
        id: format!("cast:{filename}"),
        session_id: String::new(),
        host_id: None,
        host_name: host_name_from_stem(stem, filename),
        title,
        format: "asciicast".into(),
        path: filename.to_string(),
        started_at,
        ended_at: Some(started_at + duration_ms),
        duration_ms,
        size_bytes,
        event_count: stats.event_count,
        status: "completed".into(),
    })
}

/// 收集当前仍在写的纯文本日志文件名。扫描时据此把索引行标成「进行中」，
/// 否则列表只能等会话结束才看到状态变化。
fn active_text_log_names(state: &AppState) -> std::collections::HashSet<String> {
    use std::collections::HashSet;

    let mut names = HashSet::new();
    let ssh_slots: Vec<_> = {
        let Ok(guard) = locked(&state.sessions) else {
            return names;
        };
        guard.values().map(|handle| handle.text_log_slot()).collect()
    };
    for slot in ssh_slots {
        if let Ok(guard) = locked(&slot) {
            if let Some(active) = guard.as_ref() {
                names.insert(recording_filename(active.path()));
            }
        }
    }
    let lifecycle_slots: Vec<_> = {
        let Ok(guard) = locked(&state.lifecycle_sessions) else {
            return names;
        };
        guard.values().map(|record| record.log_slots.text.clone()).collect()
    };
    for slot in lifecycle_slots {
        if let Ok(guard) = locked(&slot) {
            if let Some(active) = guard.as_ref() {
                names.insert(recording_filename(active.path()));
            }
        }
    }
    names
}

/// 从默认日志目录里的单个 `.log` 文件构造索引行。
/// 时间戳取自文件系统（创建时间不可得时退回修改时间），时长即两者之差。
fn text_log_from_file(dir: &Path, filename: &str) -> Option<SessionLog> {
    let path = dir.join(filename);
    let size_bytes = std::fs::metadata(&path).ok()?.len() as i64;
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename);
    let title = title_from_stem(stem, filename);
    let ended_at = mtime_ms(&path);
    let started_at = std::fs::metadata(&path)
        .and_then(|meta| meta.created().or_else(|_| meta.modified()))
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(ended_at);

    Some(SessionLog {
        id: format!("log:{filename}"),
        session_id: String::new(),
        host_id: None,
        host_name: host_name_from_stem(stem, filename),
        title,
        format: "text".into(),
        path: filename.to_string(),
        started_at,
        ended_at: Some(ended_at),
        duration_ms: (ended_at - started_at).max(0),
        size_bytes,
        event_count: 0,
        status: "completed".into(),
    })
}

/// 扫描「设置 → 终端 → 会话日志」默认目录下的 `.log` 文件并 upsert 索引。
/// 目录不存在返回空列表（首次使用即空态）；旧 recordings 目录的 `.cast`
/// 不再参与日志页（不迁移、不删除）。
pub fn scan_session_logs(state: &AppState) -> AppResult<Vec<SessionLog>> {
    let dir = crate::commands::settings::session_log_dir(state);
    if !dir.exists() {
        return Ok(vec![]);
    }

    let active = active_text_log_names(state);
    let mut logs = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry
            .path()
            .extension()
            .map(|ext| ext == "log")
            .unwrap_or(false)
        {
            continue;
        }
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(mut log) = text_log_from_file(&dir, &file_name) else {
            continue;
        };
        if active.contains(&file_name) {
            log.status = "recording".into();
            log.ended_at = None;
        }
        crate::db::session_logs::upsert(&state.db, &log)?;
        logs.push(log);
    }
    Ok(logs)
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `.log` 已是剥离 ANSI 的纯文本，导出 HTML 只需转义并包一层 `<pre>`。
fn text_to_html(content: &str) -> String {
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"></head><body><pre style=\"white-space:pre-wrap\">{}</pre></body></html>",
        escape_html(content)
    )
}

fn validate_export_format(format: &str) -> AppResult<()> {
    if matches!(format, "txt" | "html") {
        return Ok(());
    }
    Err(AppError::config(
        "session_log_format_invalid",
        serde_json::json!({ "format": format }),
    ))
}

pub fn list_session_logs_impl(state: &AppState) -> AppResult<Vec<SessionLog>> {
    // 文件是唯一事实源：直接返回本次扫描结果，旧 `.cast` 索引行不会混进来。
    scan_session_logs(state)
}

pub fn get_session_log_impl(state: &AppState, id: &str) -> AppResult<SessionLogDetail> {
    let log = crate::db::session_logs::get(&state.db, id)?;
    // path 必须仍是裸文件名——DB 内容可能被旧版本 / 手工编辑污染，
    // 读文件前用同一套安全校验挡住目录穿越（与 read_recording 一致）。
    if !crate::commands::settings::is_safe_recording_name(&log.path) {
        return Err(AppError::config(
            "invalid_recording_name",
            serde_json::json!({ "name": &log.path }),
        ));
    }
    let full = crate::commands::settings::session_log_dir(state).join(&log.path);
    let content = std::fs::read_to_string(&full).map_err(|e| {
        AppError::other(
            "session_log_read_failed",
            serde_json::json!({ "err": e.to_string() }),
        )
    })?;
    Ok(SessionLogDetail { log, content })
}

pub fn export_session_log_impl(state: &AppState, id: &str, format: &str) -> AppResult<String> {
    validate_export_format(format)?;
    let detail = get_session_log_impl(state, id)?;
    match format {
        "txt" => Ok(detail.content),
        // 校验已限定集合，剩余分支只可能是 html。
        _ => Ok(text_to_html(&detail.content)),
    }
}

/// 解析日志索引行并拼出安全的全路径（DB 的 path 只能是裸文件名）。
fn resolve_session_log_file(
    state: &AppState,
    id: &str,
) -> AppResult<(SessionLog, std::path::PathBuf)> {
    let log = crate::db::session_logs::get(&state.db, id)?;
    if !crate::commands::settings::is_safe_recording_name(&log.path) {
        return Err(AppError::config(
            "invalid_recording_name",
            serde_json::json!({ "name": &log.path }),
        ));
    }
    let full = crate::commands::settings::session_log_dir(state).join(&log.path);
    Ok((log, full))
}

/// 文件可能被用户或外部程序删掉：这里给出明确错误码，前端据此提示，
/// 不把「文件不存在」当成无操作静默吞掉。
fn ensure_session_log_file(full: &Path) -> AppResult<()> {
    if full.is_file() {
        return Ok(());
    }
    Err(AppError::not_found(
        "session_log_file_missing",
        serde_json::json!({ "path": full.to_string_lossy() }),
    ))
}

/// 用系统默认关联程序打开日志文件（与仓库 / SFTP 的「系统打开」同一实现）。
pub fn open_session_log_impl(state: &AppState, id: &str) -> AppResult<()> {
    let (_log, full) = resolve_session_log_file(state, id)?;
    ensure_session_log_file(&full)?;
    crate::commands::localfs::open_with_system(&full).map_err(|e| {
        AppError::other(
            "session_log_open_failed",
            serde_json::json!({ "err": e.to_string() }),
        )
    })
}

/// 在系统文件管理器中定位并选中日志文件。
pub fn reveal_session_log_impl(state: &AppState, id: &str) -> AppResult<()> {
    let (_log, full) = resolve_session_log_file(state, id)?;
    ensure_session_log_file(&full)?;
    reveal_in_file_manager(&full).map_err(|e| {
        AppError::other(
            "session_log_reveal_failed",
            serde_json::json!({ "err": e.to_string() }),
        )
    })
}

fn reveal_in_file_manager(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        // explorer 的 /select 参数要求「/select,路径」在同一次调用里；
        // 分开传两个参数会被当成「打开文件夹」而不是「选中文件」。
        match explorer_select_token(path) {
            // 必须 raw_arg：Rust 的 arg() 在路径含空格时把整个参数引号化
            // （"/select,C:\… 含空格 \f.log"），explorer 的非标准解析器识别不了
            // 引号内的 /select, 前缀，会退化成打开「文档」目录——带空格的文件名
            // （如「串口 COM4_*.log」）概率性踩坑。正确形态是只引路径段。
            Some(token) => {
                use std::os::windows::process::CommandExt;
                std::process::Command::new("explorer").raw_arg(token).spawn()?;
            }
            // 路径含双引号时 explorer 无法表达，退化为直接打开父目录（标准引号规则可用）。
            None => {
                let parent = path.parent().unwrap_or(path);
                std::process::Command::new("explorer").arg(parent).spawn()?;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg("-R").arg(path).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let parent = path.parent().unwrap_or(path);
        std::process::Command::new("xdg-open").arg(parent).spawn()?;
    }
    Ok(())
}

/// 构造 explorer 认识的 `/select,"<路径>"` 参数；路径含双引号时返回 None
/// （explorer 的引号语法无法表达，调用方退化打开父目录）。
/// 平台无关纯逻辑，Windows 测试门禁也编译（同 blur_effects_config 的防盲区模式）。
#[cfg(any(target_os = "windows", test))]
fn explorer_select_token(path: &Path) -> Option<String> {
    let s = path.to_string_lossy();
    if s.contains('"') {
        return None;
    }
    Some(format!("/select,\"{s}\""))
}

/// 导出直接写目标文件：txt 走文件拷贝，html 在 Rust 侧读取并转义后写出。
/// 全链路不把正文回传前端，避免大文件（5MiB+）把 UI 卡死。
pub fn export_session_log_to_file_impl(
    state: &AppState,
    id: &str,
    format: &str,
    target: &str,
) -> AppResult<()> {
    validate_export_format(format)?;
    if target.trim().is_empty() {
        return Err(AppError::config(
            "session_log_path_invalid",
            serde_json::json!({ "path": target }),
        ));
    }
    let (_log, source) = resolve_session_log_file(state, id)?;
    ensure_session_log_file(&source)?;
    let destination = std::path::PathBuf::from(target);
    let result = match format {
        "txt" => std::fs::copy(&source, &destination).map(|_| ()),
        // 校验已限定集合，剩余分支只可能是 html。
        _ => std::fs::read_to_string(&source)
            .and_then(|content| std::fs::write(&destination, text_to_html(&content))),
    };
    result.map_err(|e| {
        AppError::other(
            "session_log_export_failed",
            serde_json::json!({ "err": e.to_string() }),
        )
    })
}

pub fn delete_session_log_impl(state: &AppState, id: &str) -> AppResult<()> {
    let log = crate::db::session_logs::get(&state.db, id)?;
    if !crate::commands::settings::is_safe_recording_name(&log.path) {
        return Err(AppError::config(
            "invalid_recording_name",
            serde_json::json!({ "name": &log.path }),
        ));
    }
    let full = crate::commands::settings::session_log_dir(state).join(&log.path);
    match std::fs::remove_file(&full) {
        Ok(()) => {}
        // 文件已经不在了（用户手工删过）不算失败；索引仍要清掉。
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(AppError::other(
                "session_log_delete_failed",
                serde_json::json!({ "err": e.to_string() }),
            ))
        }
    }
    crate::db::session_logs::delete(&state.db, id)
}

// ── 会话级手动录制（阶段 B）──────────────────────────────────────
//
// 录制器挂在会话的共享 slot 上：会话任务持续写入，命令层负责开 / 停 / 查。
// SSH 用 `SessionHandle` 里的同名槽位；PTY / 串口 / Telnet 用 lifecycle
// session 上挂的 `LogSlots`（spawn 前由命令层准备），两者语义一致。

/// 解析一条会话的录制槽：优先 SSH handle，其次 lifecycle record。
fn slots_for(
    state: &AppState,
    session_id: &str,
) -> AppResult<crate::terminal::recorder::LogSlots> {
    if let Ok(handle) = crate::commands::session::session_handle(state, session_id) {
        return Ok(crate::terminal::recorder::LogSlots {
            rec: handle.recorder_slot(),
            text: handle.text_log_slot(),
        });
    }
    lifecycle_log_slots(state, session_id)
}

fn lifecycle_log_slots(
    state: &AppState,
    session_id: &str,
) -> AppResult<crate::terminal::recorder::LogSlots> {
    let guard = locked(&state.lifecycle_sessions)?;
    let record = guard.get(session_id).ok_or_else(|| {
        AppError::not_found(
            "session_not_found",
            serde_json::json!({ "id": session_id }),
        )
    })?;
    // SSH 的槽位在 SessionHandle 上（由 slots_for 优先取）；SFTP / Forward
    // 没有终端输出，返回空槽会「开始成功但文件恒空」，按不存在处理。
    if matches!(
        record.kind,
        crate::state::SessionKind::Ssh
            | crate::state::SessionKind::Sftp
            | crate::state::SessionKind::Forward
    ) {
        return Err(AppError::not_found(
            "session_not_found",
            serde_json::json!({ "id": session_id }),
        ));
    }
    Ok(record.log_slots.clone())
}

/// 非 SSH 传输在 spawn 前调用：拿到（并注册）本会话的两套槽位；
/// `auto_log_path` 存在时（主机档案显式开启自动日志）立刻创建纯文本 `.log`，
/// 后续输出由 sink 写入。手动 asciicast 录制槽位保持空闲，用户仍可手动开始。
pub(crate) fn prepare_log_slots(
    state: &AppState,
    session_id: &str,
    auto_log_path: Option<std::path::PathBuf>,
) -> AppResult<crate::terminal::recorder::LogSlots> {
    let slots = lifecycle_log_slots(state, session_id)?;
    if let Some(path) = auto_log_path {
        if let Ok(active) = crate::terminal::recorder::ActiveTextLog::new(
            path,
            crate::terminal::recorder::TextLogFormat::Text,
            false,
        ) {
            if let Ok(mut guard) = locked(&slots.text) {
                if guard.is_none() {
                    *guard = Some(active);
                }
            }
        }
    }
    Ok(slots)
}

fn recording_filename(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string()
}

fn recording_view(active: &crate::terminal::recorder::ActiveRecording) -> SessionLogRecording {
    SessionLogRecording {
        path: recording_filename(&active.path),
        started_at: active.started_at_ms,
        title: active.title.clone(),
    }
}

pub fn start_session_log_impl(
    state: &AppState,
    session_id: &str,
    title: &str,
    cols: Option<u32>,
    rows: Option<u32>,
) -> AppResult<SessionLogRecording> {
    let handle = slots_for(state, session_id)?;
    let slot = handle.rec;
    let mut guard = locked(&slot)?;
    if guard.is_some() {
        return Err(AppError::config(
            "session_log_already_recording",
            serde_json::json!({ "session_id": session_id }),
        ));
    }

    let path = crate::commands::settings::recording_path_for_manual(state, title)?;
    let active = crate::terminal::recorder::ActiveRecording::new(
        path,
        cols.unwrap_or(120).clamp(2, 500),
        rows.unwrap_or(30).clamp(2, 500),
        title.to_string(),
    )?;
    let view = recording_view(&active);
    *guard = Some(active);
    Ok(view)
}

pub fn stop_session_log_impl(state: &AppState, session_id: &str) -> AppResult<SessionLog> {
    let handle = slots_for(state, session_id)?;
    let slot = handle.rec;
    // 立刻释放 map 锁；take 之后 session_task 看到 None 就不再写。
    let active = locked(&slot)?.take().ok_or_else(|| {
        AppError::config(
            "session_log_not_recording",
            serde_json::json!({ "session_id": session_id }),
        )
    })?;

    let filename = recording_filename(&active.path);
    active.recorder.finish()?;

    let dir = crate::commands::settings::recording_dir(state);
    let log = cast_log_from_file(&dir, &filename).ok_or_else(|| {
        AppError::other(
            "session_log_read_failed",
            serde_json::json!({ "err": "cast file unreadable" }),
        )
    })?;
    crate::db::session_logs::upsert(&state.db, &log)?;
    Ok(log)
}

/// 会话不存在时返回 None（前端轮询 / 重连期间不应被错误弹窗打扰）。
pub fn session_log_status_impl(
    state: &AppState,
    session_id: &str,
) -> AppResult<Option<SessionLogRecording>> {
    let Ok(handle) = slots_for(state, session_id) else {
        return Ok(None);
    };
    let slot = handle.rec;
    let guard = locked(&slot)?;
    Ok(guard.as_ref().map(recording_view))
}

// ── 手动文本会话日志（Netcatty `sessionLog`，独立于 asciicast 录制）──────
//
// 入口是终端工具栏的 file-text 按钮：默认按设置目录 + 命名模板新建 `.log`，
// 不再弹保存对话框（保留 `start_manual_session_log` 供 headless / 自定义路径）。
// 这条链路和「开始录制」（脚本录制）完全独立：没有共享槽位、没有互斥关系。

fn manual_status_view(
    active: &crate::terminal::recorder::ActiveTextLog,
) -> ManualSessionLogStatus {
    ManualSessionLogStatus {
        path: active.path().to_string_lossy().into_owned(),
        started_at: active.started_at_ms,
        format: active.format.as_str().to_string(),
    }
}

pub fn start_manual_session_log_impl(
    state: &AppState,
    session_id: &str,
    path: &str,
    format: &str,
    timestamps: bool,
) -> AppResult<ManualSessionLogStatus> {
    let handle = slots_for(state, session_id)?;
    let slot = handle.text;
    let mut guard = locked(&slot)?;
    if guard.is_some() {
        return Err(AppError::config(
            "session_log_already_recording",
            serde_json::json!({ "session_id": session_id }),
        ));
    }
    let fmt = crate::terminal::recorder::TextLogFormat::from_str(format).ok_or_else(|| {
        AppError::config(
            "session_log_format_invalid",
            serde_json::json!({ "format": format }),
        )
    })?;
    let target = std::path::PathBuf::from(path);
    if path.trim().is_empty() {
        return Err(AppError::config(
            "session_log_path_invalid",
            serde_json::json!({ "path": path }),
        ));
    }
    if let Some(parent) = target.parent() {
        if !parent.exists() {
            return Err(AppError::config(
                "session_log_path_invalid",
                serde_json::json!({ "path": path }),
            ));
        }
    }
    // 用户显式选的路径：首字节到达时覆盖旧文件（与旧 truncate 语义一致），不做 -N 避让。
    let active = crate::terminal::recorder::ActiveTextLog::new_overwrite(target, fmt, timestamps)?;
    let view = manual_status_view(&active);
    *guard = Some(active);
    Ok(view)
}

pub fn stop_manual_session_log_impl(
    state: &AppState,
    session_id: &str,
) -> AppResult<ManualSessionLogStatus> {
    let handle = slots_for(state, session_id)?;
    let slot = handle.text;
    let active = locked(&slot)?.take().ok_or_else(|| {
        AppError::config(
            "session_log_not_recording",
            serde_json::json!({ "session_id": session_id }),
        )
    })?;
    let view = manual_status_view(&active);
    active.recorder.finish()?;
    Ok(view)
}

/// 工具栏「开始会话日志」：不弹保存对话框，直接按「设置 → 终端 → 会话日志」
/// 的目录与命名模板生成新的 `.log`，写入剥离 ANSI 的可打印纯文本。
/// 四类会话（SSH / 本地 / 串口 / Telnet）都能手动开始，与主机开关无关。
pub fn start_default_session_log_impl(
    state: &AppState,
    session_id: &str,
    host: &str,
    title: &str,
    protocol: &str,
) -> AppResult<ManualSessionLogStatus> {
    let handle = slots_for(state, session_id)?;
    let slot = handle.text;
    let mut guard = locked(&slot)?;
    if guard.is_some() {
        return Err(AppError::config(
            "session_log_already_recording",
            serde_json::json!({ "session_id": session_id }),
        ));
    }
    let path =
        crate::commands::settings::build_session_log_path(state, host, title, protocol);
    let active = crate::terminal::recorder::ActiveTextLog::new(
        path,
        crate::terminal::recorder::TextLogFormat::Text,
        false,
    )?;
    let view = manual_status_view(&active);
    *guard = Some(active);
    Ok(view)
}

pub fn manual_session_log_status_impl(
    state: &AppState,
    session_id: &str,
) -> AppResult<Option<ManualSessionLogStatus>> {
    let Ok(handle) = slots_for(state, session_id) else {
        return Ok(None);
    };
    let slot = handle.text;
    let guard = locked(&slot)?;
    Ok(guard.as_ref().map(manual_status_view))
}

// ── Tauri commands（薄包装，headless 直接调上面的 `*_impl`）─────────

#[tauri::command]
pub fn list_session_logs(state: State<'_, AppState>) -> AppResult<Vec<SessionLog>> {
    list_session_logs_impl(&state)
}

#[tauri::command]
pub fn get_session_log(state: State<'_, AppState>, id: String) -> AppResult<SessionLogDetail> {
    get_session_log_impl(&state, &id)
}

#[tauri::command]
pub fn export_session_log(
    state: State<'_, AppState>,
    id: String,
    format: String,
) -> AppResult<String> {
    export_session_log_impl(&state, &id, &format)
}

#[tauri::command]
pub fn delete_session_log(state: State<'_, AppState>, id: String) -> AppResult<()> {
    delete_session_log_impl(&state, &id)
}

#[tauri::command]
pub fn open_session_log(state: State<'_, AppState>, id: String) -> AppResult<()> {
    open_session_log_impl(&state, &id)
}

#[tauri::command]
pub fn reveal_session_log(state: State<'_, AppState>, id: String) -> AppResult<()> {
    reveal_session_log_impl(&state, &id)
}

#[tauri::command]
pub fn export_session_log_to_file(
    state: State<'_, AppState>,
    id: String,
    format: String,
    path: String,
) -> AppResult<()> {
    export_session_log_to_file_impl(&state, &id, &format, &path)
}

#[tauri::command]
pub fn start_session_log(
    state: State<'_, AppState>,
    session_id: String,
    title: String,
    cols: Option<u32>,
    rows: Option<u32>,
) -> AppResult<SessionLogRecording> {
    start_session_log_impl(&state, &session_id, &title, cols, rows)
}

#[tauri::command]
pub fn stop_session_log(state: State<'_, AppState>, session_id: String) -> AppResult<SessionLog> {
    stop_session_log_impl(&state, &session_id)
}

#[tauri::command]
pub fn session_log_status(
    state: State<'_, AppState>,
    session_id: String,
) -> AppResult<Option<SessionLogRecording>> {
    session_log_status_impl(&state, &session_id)
}

#[tauri::command]
pub fn start_manual_session_log(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
    format: String,
    timestamps: bool,
) -> AppResult<ManualSessionLogStatus> {
    start_manual_session_log_impl(&state, &session_id, &path, &format, timestamps)
}

#[tauri::command]
pub fn start_default_session_log(
    state: State<'_, AppState>,
    session_id: String,
    host: String,
    title: String,
    protocol: String,
) -> AppResult<ManualSessionLogStatus> {
    start_default_session_log_impl(&state, &session_id, &host, &title, &protocol)
}

#[tauri::command]
pub fn stop_manual_session_log(
    state: State<'_, AppState>,
    session_id: String,
) -> AppResult<ManualSessionLogStatus> {
    stop_manual_session_log_impl(&state, &session_id)
}

#[tauri::command]
pub fn manual_session_log_status(
    state: State<'_, AppState>,
    session_id: String,
) -> AppResult<Option<ManualSessionLogStatus>> {
    manual_session_log_status_impl(&state, &session_id)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;

    fn test_state(data_dir: PathBuf) -> AppState {
        let db = Arc::new(crate::db::Db::open_in_memory().unwrap());
        let secret_store: Arc<dyn crate::secret::SecretStore> =
            Arc::new(crate::secret::DbStore::new(db.clone()));
        AppState {
            transfer_center: Arc::new(crate::sftp::transfer_center::TransferCenter::new(
                db.clone(),
            )),
            db,
            secret_store,
            lifecycle_sessions: Default::default(),
            sessions: Default::default(),
            #[cfg(desktop)]
            pty_sessions: Default::default(),
            #[cfg(desktop)]
            serial_sessions: Default::default(),
            telnet_sessions: Default::default(),
            sftp_sessions: Default::default(),
            transfer_cancels: Default::default(),
            active_forwards: Default::default(),
            auth_waiters: Default::default(),
            passphrase_waiters: Default::default(),
            host_key_waiters: Default::default(),
            passphrase_cache: Default::default(),
            ai_sessions: Default::default(),
            ai_session_owners: Default::default(),
            ai_remote_shell_cache: Default::default(),
            data_dir,
        }
    }

    fn write_log(dir: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), body).unwrap();
    }

    const LOG_BODY: &str = "hello red <b>&\nworld\n";

    #[test]
    fn scan_lists_only_log_files_in_default_dir() {
        let temp = tempfile::tempdir().unwrap();
        let state = test_state(temp.path().to_path_buf());
        let logs_dir = crate::commands::settings::session_log_dir(&state);
        write_log(&logs_dir, "prod_web_20260603_120000.log", LOG_BODY);
        // 旧 recordings 目录的 .cast 不再参与日志页。
        write_log(
            &crate::commands::settings::recording_dir(&state),
            "legacy_20260603_120000.cast",
            "{\"version\":2}\n",
        );

        let logs = scan_session_logs(&state).unwrap();
        assert_eq!(logs.len(), 1);
        let log = &logs[0];
        assert_eq!(log.id, "log:prod_web_20260603_120000.log");
        assert_eq!(log.path, "prod_web_20260603_120000.log");
        assert_eq!(log.title, "prod web");
        assert_eq!(log.host_name, "prod web");
        assert_eq!(log.format, "text");
        assert_eq!(log.size_bytes, LOG_BODY.len() as i64);
        assert_eq!(log.status, "completed");
        assert!(log.duration_ms >= 0);
        assert!(log.ended_at.is_some());
    }

    #[test]
    fn scan_returns_empty_when_default_dir_missing() {
        let temp = tempfile::tempdir().unwrap();
        let state = test_state(temp.path().to_path_buf());
        assert!(scan_session_logs(&state).unwrap().is_empty());
    }

    #[test]
    fn export_txt_returns_plain_text_and_html_escapes_markup() {
        let temp = tempfile::tempdir().unwrap();
        let state = test_state(temp.path().to_path_buf());
        write_log(
            &crate::commands::settings::session_log_dir(&state),
            "prod_web_20260603_120000.log",
            LOG_BODY,
        );
        scan_session_logs(&state).unwrap();
        let id = "log:prod_web_20260603_120000.log";

        let txt = export_session_log_impl(&state, id, "txt").unwrap();
        assert_eq!(txt, LOG_BODY);

        let html = export_session_log_impl(&state, id, "html").unwrap();
        assert!(html.contains("<meta charset=\"utf-8\">"));
        assert!(html.contains("&lt;b&gt;&amp;"));
        assert!(!html.contains("<b>&"));
    }

    #[test]
    fn export_rejects_unsupported_format() {
        let temp = tempfile::tempdir().unwrap();
        let state = test_state(temp.path().to_path_buf());
        write_log(
            &crate::commands::settings::session_log_dir(&state),
            "prod_web_20260603_120000.log",
            LOG_BODY,
        );
        scan_session_logs(&state).unwrap();
        let id = "log:prod_web_20260603_120000.log";

        assert_eq!(
            export_session_log_impl(&state, id, "cast")
                .unwrap_err()
                .code(),
            "session_log_format_invalid"
        );
    }

    #[test]
    fn delete_removes_file_and_index() {
        let temp = tempfile::tempdir().unwrap();
        let state = test_state(temp.path().to_path_buf());
        let dir = crate::commands::settings::session_log_dir(&state);
        write_log(&dir, "prod_web_20260603_120000.log", LOG_BODY);
        scan_session_logs(&state).unwrap();

        let id = "log:prod_web_20260603_120000.log";
        delete_session_log_impl(&state, id).unwrap();
        assert!(!dir.join("prod_web_20260603_120000.log").exists());
        assert_eq!(
            crate::db::session_logs::get(&state.db, id).unwrap_err().code(),
            "session_log_not_found"
        );
    }

    #[test]
    fn export_to_file_writes_txt_and_html_without_returning_content() {
        let temp = tempfile::tempdir().unwrap();
        let state = test_state(temp.path().to_path_buf());
        write_log(
            &crate::commands::settings::session_log_dir(&state),
            "prod_web_20260603_120000.log",
            LOG_BODY,
        );
        scan_session_logs(&state).unwrap();
        let id = "log:prod_web_20260603_120000.log";

        let txt_target = temp.path().join("out.txt");
        export_session_log_to_file_impl(&state, id, "txt", txt_target.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&txt_target).unwrap(), LOG_BODY);

        let html_target = temp.path().join("out.html");
        export_session_log_to_file_impl(&state, id, "html", html_target.to_str().unwrap())
            .unwrap();
        let html = std::fs::read_to_string(&html_target).unwrap();
        assert!(html.contains("&lt;b&gt;&amp;"));
        assert!(!html.contains("<b>&"));
    }

    #[test]
    fn export_to_file_handles_five_mebibyte_log_without_frontend_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let state = test_state(temp.path().to_path_buf());
        // 5.5MiB 量级：对齐实机里 129 的 5.5MB 会话日志。
        let body = "line of log output 0123456789\n".repeat(200_000);
        write_log(
            &crate::commands::settings::session_log_dir(&state),
            "big_20260603_120000.log",
            &body,
        );
        scan_session_logs(&state).unwrap();
        let id = "log:big_20260603_120000.log";

        let txt_target = temp.path().join("big.txt");
        export_session_log_to_file_impl(&state, id, "txt", txt_target.to_str().unwrap()).unwrap();
        assert_eq!(
            std::fs::metadata(&txt_target).unwrap().len(),
            body.len() as u64
        );

        let html_target = temp.path().join("big.html");
        export_session_log_to_file_impl(&state, id, "html", html_target.to_str().unwrap())
            .unwrap();
        assert!(std::fs::metadata(&html_target).unwrap().len() > body.len() as u64);
    }

    /// explorer 参数构造在 Windows 测试门禁下真实编译：
    /// 只引路径段（/select,"path"），含空格文件名不再退化成打开「文档」；
    /// 含双引号的路径回 None 走父目录兜底。
    #[test]
    fn explorer_select_token_quotes_only_path() {
        let plain = explorer_select_token(Path::new(r"C:\Users\a\.termX\logs\127_0_0_1.log"));
        assert_eq!(
            plain.as_deref(),
            Some(r#"/select,"C:\Users\a\.termX\logs\127_0_0_1.log""#)
        );
        let spaced = explorer_select_token(Path::new(r"C:\Users\a\.termX\logs\串口 COM4_2026.log"));
        assert_eq!(
            spaced.as_deref(),
            Some(r#"/select,"C:\Users\a\.termX\logs\串口 COM4_2026.log""#)
        );
        assert_eq!(
            explorer_select_token(Path::new(r#"C:\logs\we"ird.log"#)),
            None
        );
    }

    #[test]
    fn open_and_reveal_report_missing_file_instead_of_silent_success() {
        let temp = tempfile::tempdir().unwrap();
        let state = test_state(temp.path().to_path_buf());
        let dir = crate::commands::settings::session_log_dir(&state);
        write_log(&dir, "prod_web_20260603_120000.log", LOG_BODY);
        scan_session_logs(&state).unwrap();
        std::fs::remove_file(dir.join("prod_web_20260603_120000.log")).unwrap();

        let id = "log:prod_web_20260603_120000.log";
        assert_eq!(
            open_session_log_impl(&state, id).unwrap_err().code(),
            "session_log_file_missing"
        );
        assert_eq!(
            reveal_session_log_impl(&state, id).unwrap_err().code(),
            "session_log_file_missing"
        );
        assert_eq!(
            export_session_log_to_file_impl(
                &state,
                id,
                "txt",
                temp.path().join("out.txt").to_str().unwrap()
            )
            .unwrap_err()
            .code(),
            "session_log_file_missing"
        );
    }

    #[test]
    fn title_strips_only_exact_timestamp_suffix() {
        assert_eq!(
            title_from_stem("prod_web_20260603_120000", "prod_web_20260603_120000.cast"),
            "prod web"
        );
        assert_eq!(
            title_from_stem("prod_web_2026", "prod_web_2026.cast"),
            "prod web 2026"
        );
        assert_eq!(title_from_stem("", ".cast"), ".cast");
    }

    #[test]
    fn host_name_restores_ipv4_only_for_valid_octets() {
        assert_eq!(
            host_name_from_stem("127_0_0_1_20261227_152536", "x.log"),
            "127.0.0.1"
        );
        // 非法八位组不猜 IP，退回展示标题。
        assert_eq!(host_name_from_stem("999_1_1_1_20261227_152536", "x.log"), "999 1 1 1");
        assert_eq!(host_name_from_stem("prod_web_20261227_152536", "x.log"), "prod web");
    }
}
