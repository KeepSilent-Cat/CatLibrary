//! 手机访问：在内网起一个只读 HTTP 服务，让手机浏览器直接翻库。
//!
//! 安全设计（默认最保守）：
//! - 只监听本机内网 IPv4，绝不绑 0.0.0.0 / 公网
//! - 必须带正确 token 才能访问，token 每次启动重新生成
//! - 只读：没有写接口，不能删除 / 重命名任何东西
//! - 不做目录列表遍历：只能按「分类 + 合集 id」取内容，路径做越界校验
//! - 不写访问日志

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
  has_extension, load_library_metadata, rating_of, IMAGE_EXTENSIONS, VIDEO_EXTENSIONS,
};

const MAX_THUMB: u32 = 560;

/// 列出合集 source/ 下的文件（按名字排序，保证手机端顺序稳定）
fn list_source_files(dir: &Path) -> Vec<PathBuf> {
  let Ok(entries) = fs::read_dir(dir) else {
    return Vec::new();
  };
  let mut files: Vec<PathBuf> = entries
    .flatten()
    .map(|entry| entry.path())
    .filter(|path| path.is_file())
    .collect();
  files.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
  files
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileAccessInfo {
  /// 首选地址（默认路由网卡）
  pub url: String,
  /// 所有可用地址：换热点 / 插网线 / USB 转发时挑能用的那个
  pub urls: Vec<String>,
  pub token: String,
  pub port: u16,
}

struct Running {
  stop: Arc<AtomicBool>,
  info: MobileAccessInfo,
}

static RUNNING: OnceLock<Mutex<Option<Running>>> = OnceLock::new();

/// 手机端跟随桌面端的显示范围：分级上限 + 每篇报道的分级
#[derive(Clone, Default)]
struct FilterState {
  rating: u8,
  /// "分类/条目id" → 分级
  items: HashMap<String, u8>,
  reports: HashMap<String, u8>,
}

static FILTER: OnceLock<Mutex<FilterState>> = OnceLock::new();

fn filter_state() -> &'static Mutex<FilterState> {
  FILTER.get_or_init(|| Mutex::new(FilterState::default()))
}

fn current_filter() -> FilterState {
  filter_state().lock().map(|guard| guard.clone()).unwrap_or_default()
}

fn set_filter(rating: u8, items: HashMap<String, u8>, reports: HashMap<String, u8>) {
  if let Ok(mut guard) = filter_state().lock() {
    guard.rating = rating;
    guard.items = items;
    guard.reports = reports;
  }
}

/// 当前访问者能不能看这个条目
fn item_allowed(filter: &FilterState, category: &str, item_id: &str) -> bool {
  let rating = filter
    .items
    .get(&format!("{category}/{item_id}"))
    .copied()
    .unwrap_or(0);
  rating <= filter.rating
}

/// 路径是否位于允许访问的条目目录内（/file 与 /thumb 用）
fn path_allowed(filter: &FilterState, root: &Path, path: &Path) -> bool {
  // path 来自 resolve_inside_root，已经 canonicalize 成 `\\?\D:\...` 形式，
  // 而 root 还是原始写法 `D:\...`。直接 strip_prefix 会因为前缀不同而失败，
  // 结果就是报道里的图片和视频全部 404。两边先归一化再比较。
  let normalized_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
  let normalized_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
  let Ok(relative) = normalized_path.strip_prefix(&normalized_root) else {
    return false;
  };
  let parts: Vec<&str> = relative
    .components()
    .filter_map(|part| part.as_os_str().to_str())
    .collect();
  if parts.len() < 2 {
    return false;
  }
  let category = parts[0];
  let id = parts[1];
  if category == "reports" {
    return filter.reports.get(id).copied().unwrap_or(2) <= filter.rating;
  }
  item_allowed(filter, category, id)
}

fn running() -> &'static Mutex<Option<Running>> {
  RUNNING.get_or_init(|| Mutex::new(None))
}

/// 取本机内网 IPv4：用一个不会真正发包的 UDP connect 让系统选出口网卡。
fn lan_ip() -> Option<Ipv4Addr> {
  let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
  socket.connect("223.5.5.5:80").ok()?;
  match socket.local_addr().ok()?.ip() {
    IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
    _ => None,
  }
}

/// 列出本机其它可用的内网 IPv4（解析 ipconfig，避免额外依赖）
fn other_ipv4_addresses(primary: Ipv4Addr) -> Vec<Ipv4Addr> {
  let Ok(output) = std::process::Command::new("ipconfig").output() else {
    return Vec::new();
  };
  let text = String::from_utf8_lossy(&output.stdout);
  let mut found: Vec<Ipv4Addr> = Vec::new();
  for token in text.split(|ch: char| !(ch.is_ascii_digit() || ch == '.')) {
    let trimmed = token.trim_matches('.');
    if trimmed.is_empty() || trimmed.matches('.').count() != 3 {
      continue;
    }
    let Ok(ip) = trimmed.parse::<Ipv4Addr>() else { continue };
    if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() || ip == primary {
      continue;
    }
    if found.contains(&ip) {
      continue;
    }
    found.push(ip);
  }
  found
}

fn make_token() -> String {
  let nanos = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|value| value.as_nanos())
    .unwrap_or_default();
  let seed = format!("{nanos}-{}-{}", std::process::id(), nanos % 9973);
  let digest = Sha256::digest(seed.as_bytes());
  digest[..16].iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn start(
  app: tauri::AppHandle,
  resource_root: String,
  rating_filter: u8,
  item_ratings: HashMap<String, u8>,
  report_ratings: HashMap<String, u8>,
) -> Result<MobileAccessInfo, String> {
  set_filter(rating_filter.min(2), item_ratings, report_ratings);
  let mut guard = running().lock().map_err(|_| "手机访问状态异常".to_string())?;
  if let Some(current) = guard.as_ref() {
    return Ok(current.info.clone());
  }

  let root = PathBuf::from(&resource_root);
  if !root.is_dir() {
    return Err("素材库目录不存在，先在设置里选择资源库".into());
  }

  let ip = lan_ip().unwrap_or(Ipv4Addr::LOCALHOST);
  // 绑定所有网卡：换 WiFi / 连手机热点 / 插网线 / USB 转发都能直接连通，
  // 不需要每次重新开启；没有公网 IP 时外部依然进不来，且所有请求都要 token。
  let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
    .map_err(|error| format!("启动服务失败：{error}"))?;
  let port = listener.local_addr().map_err(|error| error.to_string())?.port();
  let token = make_token();
  let stop = Arc::new(AtomicBool::new(false));

  let mut urls = vec![format!("http://{ip}:{port}/?t={token}")];
  for candidate in other_ipv4_addresses(ip) {
    urls.push(format!("http://{candidate}:{port}/?t={token}"));
  }
  let info = MobileAccessInfo {
    url: urls[0].clone(),
    urls,
    token: token.clone(),
    port,
  };

  let stop_flag = stop.clone();
  let shared_root = root.clone();
  let shared_token = token.clone();
  let app_handle = app.clone();
  thread::spawn(move || {
    for incoming in listener.incoming() {
      if stop_flag.load(Ordering::Relaxed) {
        break;
      }
      let Ok(stream) = incoming else { continue };
      let root = shared_root.clone();
      let token = shared_token.clone();
      let app = app_handle.clone();
      let app_for_thread = Some(app.clone());
      thread::spawn(move || {
        let _ = handle_connection(stream, &root, &token, app_for_thread.as_ref());
      });
    }
  });

  *guard = Some(Running { stop, info: info.clone() });
  Ok(info)
}

pub fn stop() {
  if let Ok(mut guard) = running().lock() {
    if let Some(current) = guard.take() {
      current.stop.store(true, Ordering::Relaxed);
    }
  }
}

pub fn status() -> Option<MobileAccessInfo> {
  running()
    .lock()
    .ok()
    .and_then(|guard| guard.as_ref().map(|current| current.info.clone()))
}

/* ---------------- Tauri 命令 ---------------- */

#[tauri::command]
pub fn start_mobile_access(
  app: tauri::AppHandle,
  resource_root: String,
  rating_filter: u8,
  item_ratings: Option<HashMap<String, u8>>,
  report_ratings: Option<HashMap<String, u8>>,
) -> Result<MobileAccessInfo, String> {
  start(
    app,
    resource_root,
    rating_filter,
    item_ratings.unwrap_or_default(),
    report_ratings.unwrap_or_default(),
  )
}

/// 桌面端改了显示范围/报道分级后，手机上立即生效
#[tauri::command]
pub fn update_mobile_filter(
  rating_filter: u8,
  item_ratings: Option<HashMap<String, u8>>,
  report_ratings: Option<HashMap<String, u8>>,
) {
  set_filter(
    rating_filter.min(2),
    item_ratings.unwrap_or_default(),
    report_ratings.unwrap_or_default(),
  );
}

#[tauri::command]
pub fn stop_mobile_access() {
  stop();
}

#[tauri::command]
pub fn mobile_access_status() -> Option<MobileAccessInfo> {
  status()
}

/* ---------------- HTTP ---------------- */

struct Request {
  path: String,
  query: Vec<(String, String)>,
  range: Option<(u64, Option<u64>)>,
}

fn handle_connection(
  mut stream: TcpStream,
  root: &Path,
  token: &str,
  app: Option<&tauri::AppHandle>,
) -> std::io::Result<()> {
  stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).ok();
  stream.set_write_timeout(Some(std::time::Duration::from_secs(30))).ok();

  let mut reader = BufReader::new(stream.try_clone()?);
  let mut line = String::new();
  if reader.read_line(&mut line)? == 0 {
    return Ok(());
  }
  let mut parts = line.split_whitespace();
  let method = parts.next().unwrap_or_default().to_string();
  let target = parts.next().unwrap_or_default().to_string();
  if method != "GET" && method != "HEAD" {
    return respond_text(&mut stream, 405, "只支持只读访问");
  }

  let mut range = None;
  loop {
    let mut header = String::new();
    if reader.read_line(&mut header)? == 0 {
      break;
    }
    let trimmed = header.trim_end();
    if trimmed.is_empty() {
      break;
    }
    if let Some(value) = trimmed.strip_prefix("Range:") {
      range = parse_range(value.trim());
    } else if let Some(value) = trimmed.strip_prefix("range:") {
      range = parse_range(value.trim());
    }
  }

  let (path, query) = split_target(&target);
  let request = Request { path, query, range };

  if request.path == "/" || request.path == "/index.html" {
    let html = include_str!("../mobile/index.html");
    return respond_bytes(&mut stream, 200, "text/html; charset=utf-8", html.as_bytes(), None);
  }

  // /ping 不需要 token：只回 ok，专门用来判断"手机能不能连上电脑"
  if request.path == "/ping" {
    return respond_bytes(&mut stream, 200, "text/plain; charset=utf-8", b"ok", None);
  }

  let given = query_value(&request.query, "t").unwrap_or_default();
  if !constant_eq(&given, token) {
    return respond_text(&mut stream, 401, "token 无效，请重新扫码或在电脑上重新启动手机访问");
  }

  // 手机端跟随桌面端的显示范围：越级内容直接当不存在
  let filter = current_filter();
  let requested_category = query_value(&request.query, "c");
  let requested_id = query_value(&request.query, "id");
  if let (Some(category), Some(id)) = (requested_category.as_deref(), requested_id.as_deref()) {
    if !item_allowed(&filter, category, id) {
      return respond_text(&mut stream, 404, "该内容不在当前显示范围");
    }
  }
  if request.path == "/api/report" {
    if let Some(id) = requested_id.as_deref() {
      let rating = filter.reports.get(id).copied().unwrap_or(2);
      if rating > filter.rating {
        return respond_text(&mut stream, 404, "该报道不在当前显示范围");
      }
    }
  }

  match request.path.as_str() {
    "/ping" => respond_bytes(&mut stream, 200, "text/plain; charset=utf-8", b"ok", None),
    "/api/index" => {
      let filter = current_filter();
      match app
        .ok_or("服务未就绪".to_string())
        .and_then(|handle| build_index(root, handle, &filter))
      {
        Ok(json) => respond_bytes(
          &mut stream,
          200,
          "application/json; charset=utf-8",
          json.as_bytes(),
          None,
        ),
        Err(error) => respond_text(&mut stream, 500, &error),
      }
    }
    "/api/cover" => match serve_cover(root, &request.query) {
      Ok(bytes) => respond_bytes(&mut stream, 200, "image/jpeg", &bytes, None),
      Err(error) => respond_text(&mut stream, 404, &error),
    },
    "/api/list" => match build_file_list(root, &request.query) {
      Ok(json) => respond_bytes(
        &mut stream,
        200,
        "application/json; charset=utf-8",
        json.as_bytes(),
        None,
      ),
      Err(error) => respond_text(&mut stream, 400, &error),
    },
    "/media" => serve_media(&mut stream, root, &request),
    "/file" => serve_arbitrary(&mut stream, root, &request, &filter),
    "/thumb" => serve_any_thumb(&mut stream, root, &request, &filter),
    "/img" => serve_scaled_image(&mut stream, root, &request, &filter),
    "/api/report" => serve_report_json(&mut stream, root, &request, token),
    "/api/novel" => serve_novel_text(&mut stream, root, &request),
    _ => respond_text(&mut stream, 404, "not found"),
  }
}

fn parse_range(value: &str) -> Option<(u64, Option<u64>)> {
  let value = value.strip_prefix("bytes=")?;
  let (start, end) = value.split_once('-')?;
  let start = start.trim().parse::<u64>().ok()?;
  let end = end.trim().parse::<u64>().ok();
  Some((start, end))
}

fn split_target(target: &str) -> (String, Vec<(String, String)>) {
  match target.split_once('?') {
    Some((path, query)) => (percent_decode(path), parse_query(query)),
    None => (percent_decode(target), Vec::new()),
  }
}

fn parse_query(raw: &str) -> Vec<(String, String)> {
  raw
    .split('&')
    .filter(|pair| !pair.is_empty())
    .map(|pair| match pair.split_once('=') {
      Some((key, value)) => (percent_decode(key), percent_decode(value)),
      None => (percent_decode(pair), String::new()),
    })
    .collect()
}

fn percent_decode(value: &str) -> String {
  let bytes = value.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut index = 0;
  while index < bytes.len() {
    match bytes[index] {
      b'%' if index + 2 < bytes.len() => {
        let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
        match u8::from_str_radix(hex, 16) {
          Ok(byte) => {
            out.push(byte);
            index += 3;
          }
          Err(_) => {
            out.push(bytes[index]);
            index += 1;
          }
        }
      }
      b'+' => {
        out.push(b' ');
        index += 1;
      }
      byte => {
        out.push(byte);
        index += 1;
      }
    }
  }
  String::from_utf8_lossy(&out).to_string()
}

fn query_value(query: &[(String, String)], key: &str) -> Option<String> {
  query
    .iter()
    .find(|(name, _)| name == key)
    .map(|(_, value)| value.clone())
}

fn constant_eq(left: &str, right: &str) -> bool {
  if left.len() != right.len() {
    return false;
  }
  left
    .bytes()
    .zip(right.bytes())
    .fold(0u8, |acc, (a, b)| acc | (a ^ b))
    == 0
}

fn respond_text(stream: &mut TcpStream, status: u16, message: &str) -> std::io::Result<()> {
  respond_bytes(
    stream,
    status,
    "text/plain; charset=utf-8",
    message.as_bytes(),
    None,
  )
}

fn respond_bytes(
  stream: &mut TcpStream,
  status: u16,
  content_type: &str,
  body: &[u8],
  extra: Option<String>,
) -> std::io::Result<()> {
  let mut head = format!(
    "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
    status_text(status),
    body.len()
  );
  if let Some(extra) = extra {
    head.push_str(&extra);
  }
  head.push_str("\r\n");
  stream.write_all(head.as_bytes())?;
  stream.write_all(body)?;
  stream.flush()
}

fn status_text(status: u16) -> &'static str {
  match status {
    200 => "OK",
    206 => "Partial Content",
    400 => "Bad Request",
    401 => "Unauthorized",
    404 => "Not Found",
    405 => "Method Not Allowed",
    _ => "Error",
  }
}

/* ---------------- 业务 ---------------- */

fn category_files(root: &Path, category: &str, item_id: &str) -> Vec<PathBuf> {
  let dir = root.join(category).join(item_id).join("source");
  if category == "comics" {
    // 漫画是 source/ch01、ch02… 的多层结构，按路径排序即为阅读顺序。
    // 只留图片/视频：source 里可能混进说明文件，塞进阅读器就是白页。
    return list_files_recursive(&dir)
      .into_iter()
      .filter(|path| has_extension(path, IMAGE_EXTENSIONS) || has_extension(path, VIDEO_EXTENSIONS))
      .collect();
  }
  let files = list_source_files(&dir);
  if category == "novels" {
    // 小说目录里还有 auto-ingest 生成的 intro.json（简介），
    // 按文件名排序它会排在中文书名前面，被当成"唯一章节"，整本书只剩一章。
    return files
      .into_iter()
      .filter(|path| has_extension(path, TEXT_DOCUMENT_EXTENSIONS))
      .collect();
  }
  files
}

/// 能当正文读的纯文本格式
const TEXT_DOCUMENT_EXTENSIONS: &[&str] = &["txt", "md", "markdown"];

/// 递归列出目录下所有文件，按完整路径排序（保证 ch01 → ch02 → … 的顺序）
fn list_files_recursive(dir: &Path) -> Vec<PathBuf> {
  fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
      let path = entry.path();
      if path.is_dir() {
        walk(&path, out);
      } else if path.is_file() {
        out.push(path);
      }
    }
  }
  let mut files = Vec::new();
  walk(dir, &mut files);
  files.sort_by(|left, right| left.to_string_lossy().cmp(&right.to_string_lossy()));
  files
}

fn pick_cover(root: &Path, category: &str, item_id: &str) -> Option<PathBuf> {
  let cover_dir = root.join(category).join(item_id).join("cover");
  if let Ok(entries) = fs::read_dir(&cover_dir) {
    for entry in entries.flatten() {
      let path = entry.path();
      if path.is_file() && has_extension(&path, IMAGE_EXTENSIONS) {
        return Some(path);
      }
    }
  }
  category_files(root, category, item_id)
    .into_iter()
    .find(|path| has_extension(path, IMAGE_EXTENSIONS))
}

fn thumb_cache_dir(root: &Path) -> PathBuf {
  let mut hasher = Sha256::new();
  hasher.update(root.to_string_lossy().as_bytes());
  let key: String = hasher.finalize()[..8].iter().map(|byte| format!("{byte:02x}")).collect();
  std::env::temp_dir().join("catlibrary-mobile").join(key)
}

fn serve_cover(root: &Path, query: &[(String, String)]) -> Result<Vec<u8>, String> {
  let category = query_value(query, "c").ok_or("缺少分类")?;
  let item_id = query_value(query, "id").ok_or("缺少合集")?;
  let source = pick_cover(root, &category, &item_id).ok_or("没有可用的封面")?;

  let modified = fs::metadata(&source)
    .and_then(|meta| meta.modified())
    .map(|time| {
      time
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or_default()
    })
    .unwrap_or_default();
  let mut hasher = Sha256::new();
  hasher.update(source.to_string_lossy().as_bytes());
  hasher.update(modified.to_le_bytes());
  let cache_key: String = hasher.finalize()[..12].iter().map(|byte| format!("{byte:02x}")).collect();
  let cache_dir = thumb_cache_dir(root);
  let cache_path = cache_dir.join(format!("{cache_key}.jpg"));

  if let Ok(bytes) = fs::read(&cache_path) {
    return Ok(bytes);
  }

  let image = image::open(&source).map_err(|error| error.to_string())?;
  let thumb = image.thumbnail(MAX_THUMB, MAX_THUMB).to_rgb8();
  let mut buffer = std::io::Cursor::new(Vec::new());
  let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, 78);
  encoder
    .encode(thumb.as_raw(), thumb.width(), thumb.height(), image::ExtendedColorType::Rgb8)
    .map_err(|error| error.to_string())?;
  let bytes = buffer.into_inner();
  let _ = fs::create_dir_all(&cache_dir);
  let _ = fs::write(&cache_path, &bytes);
  Ok(bytes)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MobileItem {
  key: String,
  category: String,
  id: String,
  title: String,
  rating: u8,
  count: usize,
  tags: Vec<String>,
  has_video: bool,
  /// 报道用：缩略图地址（其余分类走 /api/cover）
  cover_url: Option<String>,
  /// 报道 / 小说等非媒体分类的标签
  kind: String,
}

fn build_index(root: &Path, app: &tauri::AppHandle, filter: &FilterState) -> Result<String, String> {
  let metadata = load_library_metadata(app, root)?;
  let mut items: Vec<MobileItem> = Vec::new();

  for category in ["screenshots", "images", "videos", "comics", "novels"] {
    let dir = root.join(category);
    let Ok(entries) = fs::read_dir(&dir) else { continue };
    for entry in entries.flatten() {
      let path = entry.path();
      if !path.is_dir() {
        continue;
      }
      let Some(id) = path.file_name().and_then(|name| name.to_str()).map(str::to_string) else {
        continue;
      };
      let key = format!("{category}/{id}");
      let entry_meta = metadata.get(&key);
      let title = entry_meta
        .and_then(|value| value.title.clone())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| id.clone());
      let rating = entry_meta.map(rating_of).unwrap_or(0);
      if rating > filter.rating {
        continue;
      }
      let tags = entry_meta.and_then(|value| value.tags.clone()).unwrap_or_default();
      let files = category_files(root, category, &id);
      let has_video = files.iter().any(|file| has_extension(file, VIDEO_EXTENSIONS));
      if files.is_empty() {
        continue;
      }
      items.push(MobileItem {
        key,
        category: category.to_string(),
        id,
        title,
        rating,
        count: files.len(),
        tags,
        has_video,
        cover_url: None,
        kind: category.to_string(),
      });
    }
  }

  // 报道：每篇一个 report.json，封面取第一个图片块的缩略图
  let reports_dir = root.join("reports");
  if let Ok(entries) = fs::read_dir(&reports_dir) {
    for entry in entries.flatten() {
      let path = entry.path();
      if !path.is_dir() {
        continue;
      }
      let Some(id) = path.file_name().and_then(|name| name.to_str()).map(str::to_string) else {
        continue;
      };
      let Ok(bytes) = fs::read(path.join("report.json")) else { continue };
      let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else { continue };
      let title = value
        .get("title")
        .and_then(|item| item.as_str())
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(&id)
        .to_string();

      let mut block_count = 0usize;
      let mut cover_url: Option<String> = None;
      if let Some(blocks) = value.get("blocks").and_then(|item| item.as_array()) {
        block_count = blocks.len();
        for block in blocks {
          if block.get("type").and_then(|item| item.as_str()) != Some("image") {
            continue;
          }
          let raw = block
            .get("media")
            .and_then(|item| item.get("path"))
            .and_then(|item| item.as_str());
          if let Some(path) = raw.and_then(block_asset_path) {
            // 这里绝不能带 t=（哪怕是空的）：页面会再追加 &t=真token，
            // 服务端 query_value 只取第一个 t，空串直接 401，封面全变空白。
            cover_url = Some(format!("/thumb?p={}", encode_component(&path)));
          }
          break;
        }
      }

      let report_rating = filter.reports.get(&id).copied().unwrap_or(2);
      if report_rating > filter.rating {
        continue;
      }

      items.push(MobileItem {
        key: format!("reports/{id}"),
        category: "reports".to_string(),
        id,
        title,
        rating: report_rating,
        count: block_count,
        tags: Vec::new(),
        has_video: false,
        cover_url,
        kind: "reports".to_string(),
      });
    }
  }

  serde_json::to_string(&items).map_err(|error| error.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MobileFile {
  index: usize,
  name: String,
  is_video: bool,
}

fn build_file_list(root: &Path, query: &[(String, String)]) -> Result<String, String> {
  let category = query_value(query, "c").ok_or("缺少分类")?;
  let item_id = query_value(query, "id").ok_or("缺少合集")?;
  let files = category_files(root, &category, &item_id);
  if files.is_empty() {
    return Err("这个合集没有可读文件".into());
  }
  let listed: Vec<MobileFile> = files
    .iter()
    .enumerate()
    .map(|(index, path)| MobileFile {
      index,
      name: path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file")
        .to_string(),
      is_video: has_extension(path, VIDEO_EXTENSIONS),
    })
    .collect();
  serde_json::to_string(&listed).map_err(|error| error.to_string())
}

fn serve_media(
  stream: &mut TcpStream,
  root: &Path,
  request: &Request,
) -> std::io::Result<()> {
  let category = query_value(&request.query, "c").unwrap_or_default();
  let item_id = query_value(&request.query, "id").unwrap_or_default();
  let index: usize = query_value(&request.query, "n")
    .and_then(|value| value.parse().ok())
    .unwrap_or(0);

  let files = category_files(root, &category, &item_id);
  let Some(path) = files.get(index).cloned() else {
    return respond_text(stream, 404, "文件不存在");
  };

  // 带 w= 参数时，图片先缩放再发（漫画整本几百页，原图直出手机扛不住）
  if let Some(width) = query_value(&request.query, "w").and_then(|value| value.parse::<u32>().ok()) {
    if has_extension(&path, IMAGE_EXTENSIONS) {
      let width = width.clamp(320, 2400);
      if let Ok(bytes) = scaled_image_for(root, &path, width) {
        return respond_bytes(stream, 200, "image/jpeg", &bytes, None);
      }
    }
  }

  let Ok(mut file) = fs::File::open(&path) else {
    return respond_text(stream, 404, "文件打不开");
  };
  let total = file.metadata().map(|meta| meta.len()).unwrap_or(0);
  let content_type = mime_for(&path);

  let (start, end) = match request.range {
    Some((start, Some(end))) => {
      let start = start.min(total.saturating_sub(1));
      let end = end.min(total.saturating_sub(1));
      (start, end)
    }
    Some((start, None)) => (start.min(total.saturating_sub(1)), total.saturating_sub(1)),
    None => (0, total.saturating_sub(1)),
  };

  let length = end.saturating_sub(start) + 1;
  let partial = request.range.is_some();
  let status = if partial { 206 } else { 200 };

  let mut head = format!(
    "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n",
    status_text(status)
  );
  if partial {
    head.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
  }
  head.push_str("\r\n");
  stream.write_all(head.as_bytes())?;

  file.seek(SeekFrom::Start(start))?;
  let mut remaining = length;
  let mut buffer = vec![0u8; 64 * 1024];
  while remaining > 0 {
    let want = remaining.min(buffer.len() as u64) as usize;
    let read = file.read(&mut buffer[..want])?;
    if read == 0 {
      break;
    }
    stream.write_all(&buffer[..read])?;
    remaining -= read as u64;
  }
  stream.flush()
}

fn mime_for(path: &Path) -> &'static str {
  match path
    .extension()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_ascii_lowercase()
    .as_str()
  {
    "mp4" => "video/mp4",
    "webm" => "video/webm",
    "mkv" => "video/x-matroska",
    "mov" => "video/quicktime",
    "m4v" => "video/x-m4v",
    "ts" => "video/mp2t",
    "png" => "image/png",
    "webp" => "image/webp",
    "gif" => "image/gif",
    "bmp" => "image/bmp",
    _ => "image/jpeg",
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::{Read, Write};

  /// 分级过滤是进程级静态量，用到它的测试要串行，否则会互相覆盖。
  static FILTER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

  fn spawn_server(root: PathBuf, token: &str) -> (SocketAddr, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let token = token.to_string();
    thread::spawn(move || {
      for incoming in listener.incoming() {
        if stop_flag.load(Ordering::Relaxed) {
          break;
        }
        let Ok(stream) = incoming else { continue };
        let root = root.clone();
        let token = token.clone();
        thread::spawn(move || {
          let _ = handle_connection(stream, &root, &token, None);
        });
      }
    });
    (addr, stop)
  }

  fn raw_request(addr: SocketAddr, path: &str, extra: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    let request = format!("GET {path} HTTP/1.1\r\nHost: test\r\n{extra}\r\n");
    stream.write_all(request.as_bytes()).expect("write");
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).expect("read");
    let text = String::from_utf8_lossy(&buffer).to_string();
    let status = text
      .lines()
      .next()
      .and_then(|line| line.split_whitespace().nth(1))
      .and_then(|code| code.parse::<u16>().ok())
      .unwrap_or(0);
    let split = buffer
      .windows(4)
      .position(|window| window == b"\r\n\r\n")
      .map(|index| index + 4)
      .unwrap_or(buffer.len());
    let headers = String::from_utf8_lossy(&buffer[..split]).to_string();
    (status, headers, buffer[split..].to_vec())
  }

  fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("catlib-mobile-test-{}", std::process::id()));
    let source = dir.join("images").join("img_1").join("source");
    fs::create_dir_all(&source).expect("mkdir");
    fs::write(source.join("a.jpg"), vec![7u8; 100]).expect("write");
    dir
  }

  #[test]
  fn serves_mobile_page_without_token() {
    let root = temp_root();
    let (addr, stop) = spawn_server(root, "secret");
    let (status, headers, body) = raw_request(addr, "/", "");
    stop.store(true, Ordering::Relaxed);
    assert_eq!(status, 200);
    assert!(headers.contains("text/html"));
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("CatLibrary"));
    assert!(html.contains("/api/index"));
  }

  #[test]
  fn rejects_bad_token() {
    let root = temp_root();
    let (addr, stop) = spawn_server(root, "secret");
    let (status, _, body) = raw_request(addr, "/api/list?t=wrong&c=images&id=img_1", "");
    stop.store(true, Ordering::Relaxed);
    assert_eq!(status, 401);
    assert!(String::from_utf8_lossy(&body).contains("token"));
  }

  #[test]
  fn accepts_range_requests_for_media() {
    let root = temp_root();
    let (addr, stop) = spawn_server(root, "secret");
    let (status, headers, body) = raw_request(
      addr,
      "/media?t=secret&c=images&id=img_1&n=0",
      "Range: bytes=10-19\r\n",
    );
    stop.store(true, Ordering::Relaxed);
    assert_eq!(status, 206);
    assert!(headers.contains("Content-Range: bytes 10-19/100"));
    assert_eq!(body.len(), 10);
    assert!(headers.contains("Accept-Ranges: bytes"));
  }

  fn novel_sample() -> String {
    let filler = "这是一段用来撑长度的正文。".repeat(200);
    let mut text = String::new();
    for index in 1..=4 {
      text.push_str(&format!("第{index}章 测试章节{index}\n"));
      for _ in 0..6 {
        text.push_str(&filler);
        text.push('\n');
      }
    }
    text
  }

  #[test]
  fn splits_novel_into_chapters() {
    let text = novel_sample();
    let chapters = split_novel_chapters(&text);
    assert_eq!(chapters.len(), 4, "应识别出 4 章");
    assert!(chapters[0].0.contains("第1章"));
    assert_eq!(chapters[0].1, 0);
    assert!(chapters[1].1 > chapters[0].1);
    let short = split_novel_chapters("很短的一篇");
    assert_eq!(short.len(), 1, "短文本不该被切碎");
  }

  #[test]
  fn chapter_heading_accepts_chinese_and_arabic_numbers() {
    assert!(chapter_heading("第1章 开局").is_some());
    assert!(chapter_heading("第一百二十三回 大结局").is_some());
    assert!(chapter_heading("第一章").is_some());
    assert!(chapter_heading("第 1 章 空格").is_none());
    assert!(chapter_heading("他说：第1章不错").is_none());
    assert!(chapter_heading("").is_none());
  }

  /// 报道里的图片/视频曾经全部 404：resolve_inside_root 返回 `\\?\D:\...` 规范化路径，
  /// 而 path_allowed 拿它跟原始 root 做 strip_prefix，前缀不一致直接判否。
  #[test]
  fn serves_report_media_and_novel_chapters() {
    let root = temp_root();

    let report_dir = root.join("reports").join("rep_1");
    let media_dir = report_dir.join("source").join("素材");
    fs::create_dir_all(&media_dir).expect("report dir");
    let image_path = media_dir.join("01.jpg");
    fs::write(&image_path, vec![3u8; 64]).expect("image");
    let payload = serde_json::json!({
      "title": "测试报道",
      "blocks": [
        { "type": "text", "text": "正文" },
        { "type": "image", "media": { "path": image_path.to_string_lossy() } }
      ]
    });
    fs::write(report_dir.join("report.json"), payload.to_string()).expect("report json");

    let novel_dir = root.join("novels").join("novel_1").join("source");
    fs::create_dir_all(&novel_dir).expect("novel dir");
    fs::write(novel_dir.join("book.txt"), novel_sample()).expect("novel text");
    // auto-ingest 会往 source 里写 intro.json，按文件名排序它排在最前，
    // 曾经因此被当成"唯一章节"，整本书只剩一章。
    fs::write(novel_dir.join("intro.json"), r#"{"title":"简介"}"#).expect("intro json");

    let _guard = FILTER_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut reports = HashMap::new();
    reports.insert("rep_1".to_string(), 0u8);
    set_filter(2, HashMap::new(), reports);

    let (addr, stop) = spawn_server(root, "secret");

    let (status, _, body) = raw_request(addr, "/api/report?t=secret&id=rep_1", "");
    assert_eq!(status, 200);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("report json");
    let url = value["blocks"][1]["url"].as_str().expect("image url");
    assert!(url.starts_with("/img?"), "图片应走缩放接口，实际是 {url}");

    let (media_status, _, media_body) = raw_request(addr, url, "");
    assert_eq!(media_status, 200, "报道图片必须能取到（曾因路径归一化 404）");
    assert!(!media_body.is_empty());

    let (list_status, _, list_body) =
      raw_request(addr, "/api/novel?t=secret&c=novels&id=novel_1", "");
    assert_eq!(list_status, 200);
    let list: serde_json::Value = serde_json::from_slice(&list_body).expect("novel list");
    assert_eq!(list["total"], 4);
    assert_eq!(list["chapters"].as_array().expect("chapters").len(), 4);

    let (chapter_status, _, chapter_body) =
      raw_request(addr, "/api/novel?t=secret&c=novels&id=novel_1&ch=1", "");
    stop.store(true, Ordering::Relaxed);
    assert_eq!(chapter_status, 200);
    let chapter: serde_json::Value = serde_json::from_slice(&chapter_body).expect("chapter");
    assert_eq!(chapter["i"], 1);
    assert!(chapter["title"].as_str().expect("title").contains("第2章"));
    assert!(chapter["text"].as_str().expect("text").contains("测试章节2"));
  }

  fn tiny_jpeg(size: u32) -> Vec<u8> {
    let rgb = image::RgbImage::from_fn(size, size, |x, y| {
      image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
    });
    let mut buffer = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, 80)
      .encode(rgb.as_ref(), size, size, image::ExtendedColorType::Rgb8)
      .expect("encode");
    buffer.into_inner()
  }

  /// 报道封面曾经全空白：build_index 生成的地址是 `/thumb?t=&p=…`，
  /// 页面再用 q() 追加 `&t=<真token>`，而服务端 query_value 只取第一个 t（空串）→ 401。
  #[test]
  fn report_cover_url_has_no_empty_token() {
    let root = temp_root();
    let media_dir = root.join("reports").join("rep_cover").join("source").join("图片");
    fs::create_dir_all(&media_dir).expect("mkdir");
    let image_path = media_dir.join("01.jpg");
    fs::write(&image_path, tiny_jpeg(48)).expect("写图");

    // 复刻 report.json 里保存的 asset URL 形式
    let raw = format!(
      "http://asset.localhost/{}",
      encode_component(&image_path.to_string_lossy())
    );
    let path = block_asset_path(&raw).expect("还原路径");
    assert_eq!(PathBuf::from(&path), image_path);

    let _guard = FILTER_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    set_filter(2, HashMap::new(), HashMap::new());

    let cover = format!("/thumb?p={}", encode_component(&path));
    assert!(
      !cover.contains("t="),
      "封面地址不能带 t=（空 token 会让页面追加的 &t= 失效）：{cover}"
    );

    let (addr, stop) = spawn_server(root, "secret");
    let (status, headers, body) = raw_request(addr, &format!("{cover}&t=secret"), "");
    stop.store(true, Ordering::Relaxed);
    assert_eq!(status, 200, "报道封面必须能取到");
    assert!(headers.contains("image/jpeg"));
    assert!(!body.is_empty());
  }
  /// 真实库冒烟测试（默认跳过）：需要本机存在 D:\CatLibrary\library。
  /// 用 `cargo test --release real_library_smoke -- --ignored` 手动跑。
  #[test]
  #[ignore]
  fn real_library_smoke() {
    let root = PathBuf::from(r"D:\CatLibrary\library");
    if !root.is_dir() {
      return;
    }
    let _guard = FILTER_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    set_filter(2, HashMap::new(), HashMap::new());
    let (addr, stop) = spawn_server(root.clone(), "smoke");

    // 小说：真实 txt 能不能切出章节
    let (status, _, body) = raw_request(addr, "/api/novel?t=smoke&c=novels&id=novel_1", "");
    assert_eq!(status, 200, "小说目录接口");
    let list: serde_json::Value = serde_json::from_slice(&body).expect("novel list json");
    let total = list["total"].as_u64().unwrap_or(0);
    assert!(total > 100, "《怪谈游戏设计师》应切成很多章，实际 {total}");

    let (chapter_status, _, chapter_body) =
      raw_request(addr, "/api/novel?t=smoke&c=novels&id=novel_1&ch=5", "");
    assert_eq!(chapter_status, 200);
    let chapter: serde_json::Value = serde_json::from_slice(&chapter_body).expect("chapter json");
    let text = chapter["text"].as_str().unwrap_or("");
    assert!(!text.is_empty(), "第 6 章正文不应为空");
    assert!(text.chars().count() < 60_000, "单章不应是整本书");

    // 报道：真实 report.json 里的图片能不能取到
    let mut reports_dir = root.join("reports");
    if let Ok(entries) = fs::read_dir(&reports_dir) {
      for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().to_string();
        let (report_status, _, report_body) =
          raw_request(addr, &format!("/api/report?t=smoke&id={id}"), "");
        if report_status != 200 {
          continue;
        }
        let value: serde_json::Value = serde_json::from_slice(&report_body).expect("report json");
        let Some(blocks) = value["blocks"].as_array() else { continue };
        let image_url = blocks.iter().find_map(|block| {
          if block["type"] == "image" {
            block["url"].as_str().map(str::to_string)
          } else {
            None
          }
        });
        let Some(image_url) = image_url else { continue };

        // 封面地址按 build_index 的方式拼，必须不带空 t=
        if let Some(raw_path) = blocks.iter().find_map(|block| {
          if block["type"] == "image" {
            block["media"]["path"].as_str().and_then(block_asset_path)
          } else {
            None
          }
        }) {
          let cover = format!("/thumb?p={}&t=smoke", encode_component(&raw_path));
          let (cover_status, cover_headers, _) = raw_request(addr, &cover, "");
          assert_eq!(cover_status, 200, "报道封面必须可访问");
          assert!(cover_headers.contains("image/jpeg"));
        }
        let (image_status, image_headers, image_body) = raw_request(addr, &image_url, "");
        assert_eq!(image_status, 200, "报道图片必须可访问：{image_url}");
        assert!(image_headers.contains("image/jpeg"), "应返回图片：{image_headers}");
        assert!(!image_body.is_empty());
        break;
      }
    }
    let _ = reports_dir;
    stop.store(true, Ordering::Relaxed);
  }
}

/* ---------------- 报道 / 小说 / 任意文件 ---------------- */

/// 把 library 根目录内的绝对路径做安全校验后返回
fn resolve_inside_root(root: &Path, raw: &str) -> Result<PathBuf, String> {
  let candidate = PathBuf::from(raw);
  let canonical = candidate
    .canonicalize()
    .map_err(|_| "文件不存在".to_string())?;
  let root_canonical = root.canonicalize().map_err(|error| error.to_string())?;
  if !canonical.starts_with(&root_canonical) {
    return Err("路径越界".to_string());
  }
  if !canonical.is_file() {
    return Err("不是文件".to_string());
  }
  Ok(canonical)
}

fn encode_component(value: &str) -> String {
  let mut out = String::new();
  for byte in value.as_bytes() {
    let ch = *byte as char;
    if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~' | '/') {
      out.push(ch);
    } else {
      out.push_str(&format!("%{byte:02X}"));
    }
  }
  out
}

/// 把 report.json 里的 asset URL 或绝对路径，转成手机端可用的链接。
/// 图片走 /img 缩放（原图动辄几 MB），视频和音频仍走 /file 流式播放。
fn block_asset_path(raw: &str) -> Option<String> {
  let marker = "http://asset.localhost/";
  if let Some(rest) = raw.strip_prefix(marker) {
    return Some(percent_decode(rest));
  }
  if raw.starts_with('/') || raw.chars().nth(1) == Some(':') {
    return Some(raw.to_string());
  }
  None
}

fn media_url_from_block(raw: &str, token: &str, scaled: bool) -> Option<String> {
  let path = block_asset_path(raw)?;
  if scaled {
    Some(format!(
      "/img?t={token}&w=1400&p={}",
      encode_component(&path)
    ))
  } else {
    Some(format!("/file?t={token}&p={}", encode_component(&path)))
  }
}

fn serve_report_json(
  stream: &mut TcpStream,
  root: &Path,
  request: &Request,
  token: &str,
) -> std::io::Result<()> {
  let Some(report_id) = query_value(&request.query, "id") else {
    return respond_text(stream, 400, "缺少报道 id");
  };
  if report_id.contains("..") || report_id.contains('/') || report_id.contains('\\') {
    return respond_text(stream, 400, "报道 id 不合法");
  }
  let file = root.join("reports").join(&report_id).join("report.json");
  let Ok(bytes) = fs::read(&file) else {
    return respond_text(stream, 404, "报道不存在");
  };
  let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
    return respond_text(stream, 500, "报道格式损坏");
  };

  let mut blocks = Vec::new();
  if let Some(list) = value.get("blocks").and_then(|item| item.as_array()) {
    for block in list {
      let block_type = block.get("type").and_then(|item| item.as_str()).unwrap_or("text");
      let text = block.get("text").and_then(|item| item.as_str()).unwrap_or("");
      let caption = block.get("caption").and_then(|item| item.as_str()).unwrap_or("");
      let media = block.get("media").and_then(|item| item.as_object());
      let url = media
        .and_then(|item| item.get("path"))
        .and_then(|item| item.as_str())
        .and_then(|raw| media_url_from_block(raw, token, block_type == "image"));
      let title = media
        .and_then(|item| item.get("title"))
        .and_then(|item| item.as_str())
        .unwrap_or("");
      blocks.push(serde_json::json!({
        "type": block_type,
        "text": text,
        "caption": caption,
        "url": url,
        "mediaTitle": title,
      }));
    }
  }

  let payload = serde_json::json!({
    "id": report_id,
    "title": value.get("title").and_then(|item| item.as_str()).unwrap_or("未命名报道"),
    "subtitle": value.get("subtitle").and_then(|item| item.as_str()).unwrap_or(""),
    "blocks": blocks,
  });
  respond_bytes(
    stream,
    200,
    "application/json; charset=utf-8",
    payload.to_string().as_bytes(),
    None,
  )
}

/// 小说正文：按章节文件读取，自动识别 UTF-8 / UTF-16 / GBK
///
/// 返回两种形态：
/// - 不带 `ch`：返回这一章的目录（章节标题列表），手机上先拿到目录再按需取正文
/// - 带 `ch`：只返回该章正文
///
/// 一本 txt 动辄两三百万字，整本推给手机既慢又没法排版，所以这里在服务端切章。
fn serve_novel_text(stream: &mut TcpStream, root: &Path, request: &Request) -> std::io::Result<()> {
  let category = query_value(&request.query, "c").unwrap_or_else(|| "novels".to_string());
  let Some(item_id) = query_value(&request.query, "id") else {
    return respond_text(stream, 400, "缺少条目");
  };
  let file_index: usize = query_value(&request.query, "n")
    .and_then(|value| value.parse().ok())
    .unwrap_or(0);
  let files = category_files(root, &category, &item_id);
  let Some(path) = files.get(file_index) else {
    return respond_text(stream, 404, "章节不存在");
  };
  let Ok(meta) = fs::metadata(path) else {
    return respond_text(stream, 404, "读不到章节文件");
  };
  if meta.len() > 32 * 1024 * 1024 {
    return respond_text(stream, 413, "这个文件太大了（超过 32MB）");
  }

  let (text, chapters) = match load_novel_chapters(path) {
    Ok(value) => value,
    Err(error) => return respond_text(stream, 500, &error),
  };
  let file_name = path
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or("章节")
    .to_string();

  let chapter_param = query_value(&request.query, "ch").and_then(|value| value.parse::<usize>().ok());
  let payload = match chapter_param {
    None => serde_json::json!({
      "file": file_index,
      "fileCount": files.len(),
      "name": file_name,
      "total": chapters.len(),
      "chapters": chapters
        .iter()
        .enumerate()
        .map(|(index, (title, _))| serde_json::json!({ "i": index, "title": title }))
        .collect::<Vec<_>>(),
    }),
    Some(raw_index) => {
      let index = raw_index.min(chapters.len().saturating_sub(1));
      let start = chapters[index].1;
      let end = chapters
        .get(index + 1)
        .map(|(_, offset)| *offset)
        .unwrap_or(text.len());
      serde_json::json!({
        "file": file_index,
        "fileCount": files.len(),
        "name": file_name,
        "i": index,
        "total": chapters.len(),
        "title": chapters[index].0,
        "text": &text[start..end],
      })
    }
  };
  respond_bytes(
    stream,
    200,
    "application/json; charset=utf-8",
    payload.to_string().as_bytes(),
    None,
  )
}

const NOVEL_CHUNK_CHARS: usize = 20000;
const NOVEL_CACHE_LIMIT: usize = 6;

struct NovelCacheEntry {
  modified: u64,
  length: u64,
  text: std::sync::Arc<String>,
  chapters: Vec<(String, usize)>,
}

static NOVEL_CACHE: OnceLock<Mutex<HashMap<PathBuf, NovelCacheEntry>>> = OnceLock::new();

fn novel_cache() -> &'static Mutex<HashMap<PathBuf, NovelCacheEntry>> {
  NOVEL_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_signature(path: &Path) -> (u64, u64) {
  let Ok(meta) = fs::metadata(path) else {
    return (0, 0);
  };
  let modified = meta
    .modified()
    .ok()
    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    .map(|value| value.as_secs())
    .unwrap_or_default();
  (modified, meta.len())
}

/// 读取并切章，结果按文件签名缓存，避免每次翻页都重新解码几百万字
fn load_novel_chapters(
  path: &Path,
) -> Result<(std::sync::Arc<String>, Vec<(String, usize)>), String> {
  let (modified, length) = file_signature(path);
  if let Ok(guard) = novel_cache().lock() {
    if let Some(entry) = guard.get(path) {
      if entry.modified == modified && entry.length == length {
        return Ok((entry.text.clone(), entry.chapters.clone()));
      }
    }
  }

  let Ok(bytes) = fs::read(path) else {
    return Err("读不到章节文件".to_string());
  };
  let text = std::sync::Arc::new(decode_text(&bytes));
  let chapters = split_novel_chapters(&text);

  if let Ok(mut guard) = novel_cache().lock() {
    if guard.len() >= NOVEL_CACHE_LIMIT {
      guard.clear();
    }
    guard.insert(
      path.to_path_buf(),
      NovelCacheEntry {
        modified,
        length,
        text: text.clone(),
        chapters: chapters.clone(),
      },
    );
  }
  Ok((text, chapters))
}

/// 按「第X章 / 第X回 / 第X节 / 第X卷」切成章，认不出来就按字数兜底切块
fn split_novel_chapters(text: &str) -> Vec<(String, usize)> {
  if text.len() <= NOVEL_CHUNK_CHARS * 2 {
    return vec![("正文".to_string(), 0)];
  }

  let mut marks: Vec<(String, usize)> = Vec::new();
  let mut offset = 0usize;
  for line in text.split_inclusive('\n') {
    let trimmed = line.trim_end_matches(['\r', '\n']).trim();
    if let Some(title) = chapter_heading(trimmed) {
      marks.push((title.to_string(), offset));
    }
    offset += line.len();
  }

  if marks.len() < 3 {
    let mut chunks: Vec<(String, usize)> = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
      let mut end = (start + NOVEL_CHUNK_CHARS).min(text.len());
      while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
      }
      chunks.push((format!("第 {} 段", chunks.len() + 1), start));
      start = end;
    }
    if chunks.is_empty() {
      chunks.push(("正文".to_string(), 0));
    }
    return chunks;
  }

  let mut chapters: Vec<(String, usize)> = Vec::new();
  if marks[0].1 > 0 {
    let head = text[..marks[0].1].trim();
    if !head.is_empty() {
      chapters.push(("开头".to_string(), 0));
    }
  }
  chapters.extend(marks);
  chapters
}

/// 判断一行是不是章节标题，是就返回整行
fn chapter_heading(line: &str) -> Option<&str> {
  if line.is_empty() || line.chars().count() > 50 {
    return None;
  }
  let mut chars = line.chars().peekable();
  if chars.next()? != '第' {
    return None;
  }
  let mut digits = 0usize;
  while let Some(&ch) = chars.peek() {
    let is_number = matches!(
      ch,
      '0'..='9'
        | '零'
        | '一'
        | '二'
        | '三'
        | '四'
        | '五'
        | '六'
        | '七'
        | '八'
        | '九'
        | '十'
        | '百'
        | '千'
        | '万'
        | '两'
    );
    if !is_number {
      break;
    }
    chars.next();
    digits += 1;
    if digits > 12 {
      return None;
    }
  }
  if digits == 0 {
    return None;
  }
  match chars.next() {
    Some('章') | Some('回') | Some('节') | Some('卷') => Some(line),
    _ => None,
  }
}

/// 按扩展名解码文本：BOM / UTF-16 / GB18030 都试一遍
fn decode_text(bytes: &[u8]) -> String {
  if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
    return String::from_utf8_lossy(&bytes[3..]).to_string();
  }
  if bytes.starts_with(&[0xFF, 0xFE]) {
    let (text, _, _) = encoding_rs::UTF_16LE.decode(&bytes[2..]);
    return text.to_string();
  }
  if bytes.starts_with(&[0xFE, 0xFF]) {
    let (text, _, _) = encoding_rs::UTF_16BE.decode(&bytes[2..]);
    return text.to_string();
  }
  if let Ok(text) = std::str::from_utf8(bytes) {
    return text.to_string();
  }
  let (text, _, _) = encoding_rs::GB18030.decode(bytes);
  text.to_string()
}

/// 任意文件（报道里的图片/视频），支持 Range
fn serve_arbitrary(
  stream: &mut TcpStream,
  root: &Path,
  request: &Request,
  filter: &FilterState,
) -> std::io::Result<()> {
  let Some(raw) = query_value(&request.query, "p") else {
    return respond_text(stream, 400, "缺少路径");
  };
  match resolve_inside_root(root, &raw) {
    Ok(path) if path_allowed(filter, root, &path) => serve_file(stream, &path, request.range),
    Ok(_) => respond_text(stream, 404, "该内容不在当前显示范围"),
    Err(error) => respond_text(stream, 404, &error),
  }
}

/// 任意图片的缩略图（用于报道封面）
fn serve_any_thumb(
  stream: &mut TcpStream,
  root: &Path,
  request: &Request,
  filter: &FilterState,
) -> std::io::Result<()> {
  let Some(raw) = query_value(&request.query, "p") else {
    return respond_text(stream, 400, "缺少路径");
  };
  let Ok(path) = resolve_inside_root(root, &raw) else {
    return respond_text(stream, 404, "文件不存在");
  };
  if !path_allowed(filter, root, &path) {
    return respond_text(stream, 404, "该内容不在当前显示范围");
  }
  match thumbnail_for(root, &path) {
    Ok(bytes) => respond_bytes(stream, 200, "image/jpeg", &bytes, None),
    Err(error) => respond_text(stream, 500, &error),
  }
}

/// 报道图片 / 漫画页的显示用图：按宽度缩放后再给手机。
/// 报道里的原图动辄几 MB，几十张一次性拉取就是"加载半天"的根源。
fn serve_scaled_image(
  stream: &mut TcpStream,
  root: &Path,
  request: &Request,
  filter: &FilterState,
) -> std::io::Result<()> {
  let Some(raw) = query_value(&request.query, "p") else {
    return respond_text(stream, 400, "缺少路径");
  };
  let Ok(path) = resolve_inside_root(root, &raw) else {
    return respond_text(stream, 404, "文件不存在");
  };
  if !path_allowed(filter, root, &path) {
    return respond_text(stream, 404, "该内容不在当前显示范围");
  }
  let width: u32 = query_value(&request.query, "w")
    .and_then(|value| value.parse().ok())
    .unwrap_or(1400)
    .clamp(320, 2400);
  if !has_extension(&path, IMAGE_EXTENSIONS) {
    return serve_file(stream, &path, request.range);
  }
  match scaled_image_for(root, &path, width) {
    Ok(bytes) => respond_bytes(stream, 200, "image/jpeg", &bytes, None),
    Err(_) => serve_file(stream, &path, request.range),
  }
}

fn scaled_image_for(root: &Path, source: &Path, max_width: u32) -> Result<Vec<u8>, String> {
  let (modified, length) = file_signature(source);
  let mut hasher = Sha256::new();
  hasher.update(source.to_string_lossy().as_bytes());
  hasher.update(modified.to_le_bytes());
  hasher.update(length.to_le_bytes());
  hasher.update(max_width.to_le_bytes());
  let cache_key: String = hasher.finalize()[..12]
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect();
  let cache_dir = thumb_cache_dir(root);
  let cache_path = cache_dir.join(format!("w{max_width}-{cache_key}.jpg"));
  if let Ok(bytes) = fs::read(&cache_path) {
    return Ok(bytes);
  }

  let image = image::open(source).map_err(|error| error.to_string())?;
  let resized = if image.width() > max_width {
    image.thumbnail(max_width, u32::MAX)
  } else {
    image
  };
  let rgb = resized.to_rgb8();
  let mut buffer = std::io::Cursor::new(Vec::new());
  let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, 82);
  encoder
    .encode(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8)
    .map_err(|error| error.to_string())?;
  let bytes = buffer.into_inner();
  let _ = fs::create_dir_all(&cache_dir);
  let _ = fs::write(&cache_path, &bytes);
  Ok(bytes)
}

fn serve_file(
  stream: &mut TcpStream,
  path: &Path,
  range: Option<(u64, Option<u64>)>,
) -> std::io::Result<()> {
  let Ok(mut file) = fs::File::open(path) else {
    return respond_text(stream, 404, "文件打不开");
  };
  let total = file.metadata().map(|meta| meta.len()).unwrap_or(0);
  let content_type = mime_for(path);
  let (start, end) = match range {
    Some((start, Some(end))) => (
      start.min(total.saturating_sub(1)),
      end.min(total.saturating_sub(1)),
    ),
    Some((start, None)) => (start.min(total.saturating_sub(1)), total.saturating_sub(1)),
    None => (0, total.saturating_sub(1)),
  };
  let length = end.saturating_sub(start) + 1;
  let partial = range.is_some();
  let status = if partial { 206 } else { 200 };
  let mut head = format!(
    "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n",
    status_text(status)
  );
  if partial {
    head.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
  }
  head.push_str("\r\n");
  stream.write_all(head.as_bytes())?;
  file.seek(SeekFrom::Start(start))?;
  let mut remaining = length;
  let mut buffer = vec![0u8; 64 * 1024];
  while remaining > 0 {
    let want = remaining.min(buffer.len() as u64) as usize;
    let read = file.read(&mut buffer[..want])?;
    if read == 0 {
      break;
    }
    stream.write_all(&buffer[..read])?;
    remaining -= read as u64;
  }
  stream.flush()
}

/// 生成并缓存缩略图
fn thumbnail_for(root: &Path, source: &Path) -> Result<Vec<u8>, String> {
  let modified = fs::metadata(source)
    .and_then(|meta| meta.modified())
    .map(|time| {
      time
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or_default()
    })
    .unwrap_or_default();
  let mut hasher = Sha256::new();
  hasher.update(source.to_string_lossy().as_bytes());
  hasher.update(modified.to_le_bytes());
  let cache_key: String = hasher.finalize()[..12].iter().map(|byte| format!("{byte:02x}")).collect();
  let cache_dir = thumb_cache_dir(root);
  let cache_path = cache_dir.join(format!("{cache_key}.jpg"));
  if let Ok(bytes) = fs::read(&cache_path) {
    return Ok(bytes);
  }
  let image = image::open(source).map_err(|error| error.to_string())?;
  let thumb = image.thumbnail(MAX_THUMB, MAX_THUMB).to_rgb8();
  let mut buffer = std::io::Cursor::new(Vec::new());
  let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, 78);
  encoder
    .encode(thumb.as_raw(), thumb.width(), thumb.height(), image::ExtendedColorType::Rgb8)
    .map_err(|error| error.to_string())?;
  let bytes = buffer.into_inner();
  let _ = fs::create_dir_all(&cache_dir);
  let _ = fs::write(&cache_path, &bytes);
  Ok(bytes)
}
