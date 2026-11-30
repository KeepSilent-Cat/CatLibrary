use serde::{Deserialize, Serialize};
use std::{
  collections::HashMap,
  env, fs,
  io::{Read, Write},
  path::{Path, PathBuf},
  sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
  },
};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

mod mobile_server;

pub(crate) const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "gif"];
/// 列表卡片缩略图的最长边（像素）。卡片只有几百像素宽，列表页改加载这个尺寸，
/// 避免放大窗口/全屏时几十张卡片同时解码原始大图造成的卡顿。
const THUMBNAIL_MAX_SIZE: u32 = 480;
/// 缩略图磁盘缓存目录名（放在应用数据目录，不污染用户的素材库）
const THUMBNAIL_DIR_NAME: &str = "thumbnails";
pub(crate) const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "avi", "mov", "webm", "wmv", "m4v"];
const GAME_FILE_EXTENSIONS: &[&str] = &["exe", "apk", "zip", "rar", "7z", "001", "iso"];
const AUDIO_EXTENSIONS: &[&str] = &["mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "wma"];
/// 小说可导入/阅读的文件：纯文本、epub（解析出正文）、zip（解出包内 txt）
const NOVEL_EXTENSIONS: &[&str] = &["txt", "md", "markdown", "epub", "zip"];
const PREFERRED_GAME_IMAGE_NAMES: &[&str] = &["cover", "poster", "title", "icon", "presplash_background"];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibrarySourceEntry {
  name: String,
  path: String,
  relative_path: String,
  is_directory: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryItemPayload {
  id: String,
  title: String,
  /// 艺名/译名（用户自行翻译的展示名，无则为 None）
  alt_name: Option<String>,
  category: String,
  summary: String,
  relative_path: String,
  cover_type: String,
  cover_path: Option<String>,
  /// 列表用封面缩略图路径；为空表示前端应回退到 cover_path（缩略图生成失败/原图已足够小）
  cover_thumb_path: Option<String>,
  preview_path: Option<String>,
  preview_image_paths: Vec<String>,
  source_count: usize,
  modified_at: u64,
  source_entries: Vec<LibrarySourceEntry>,
  /// 内容分级：0=全年龄 1=擦边R15 2=18+（旧数据由 adult 转换）
  rating: u8,
  /// 用户自定义标签（跨分类筛选）
  tags: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryIndexPayload {
  images: Vec<LibraryItemPayload>,
  videos: Vec<LibraryItemPayload>,
  games: Vec<LibraryItemPayload>,
  comics: Vec<LibraryItemPayload>,
  screenshots: Vec<LibraryItemPayload>,
  music: Vec<LibraryItemPayload>,
  live2d: Vec<LibraryItemPayload>,
  novels: Vec<LibraryItemPayload>,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct LibraryMetadataEntry {
  title: Option<String>,
  summary: Option<String>,
  /// 敏感内容标记（旧字段，兼容历史数据：true=18+）
  adult: Option<bool>,
  /// 内容分级：0=全年龄 1=擦边R15 2=18+；优先于 adult
  rating: Option<u8>,
  /// 用户自定义标签（分类/筛选用，空/缺省表示无标签）
  tags: Option<Vec<String>>,
  /// 艺名/译名：用户自行翻译的展示名（原名保留在 title，艺名有值时优先展示）
  alt_name: Option<String>,
  /// 游戏启动程序路径（手动绑定后记录，启动游戏时优先于自动探测）
  launch_path: Option<String>,
}

/// 从 metadata 解析内容分级：rating 优先，adult 兜底（true→2）
pub(crate) fn rating_of(entry: &LibraryMetadataEntry) -> u8 {
  if let Some(rating) = entry.rating {
    return rating.min(2);
  }
  2
}

/// 规范化标签：去首尾空白、丢弃空串、去重（保持输入顺序）
fn normalize_tags(tags: Vec<String>) -> Vec<String> {
  let mut result: Vec<String> = Vec::new();
  for tag in tags {
    let trimmed = tag.trim().to_string();
    if trimmed.is_empty() {
      continue;
    }
    if !result.iter().any(|existing| existing == &trimmed) {
      result.push(trimmed);
    }
  }
  result
}

/// 从 metadata 读取标签列表
fn tags_of(entry: &LibraryMetadataEntry) -> Vec<String> {
  entry.tags.clone().unwrap_or_default()
}

/// 运行期把资源根目录加入 asset 协议白名单。
///
/// tauri.conf.json 里的 assetProtocol.scope 只放行最小范围（应用数据目录），
/// 素材库位置由用户在设置里自由指定，所以必须在真正扫描时按需授权。
/// 用 canonicalize 后的路径，避免盘符大小写/短路径与前端传入的写法不一致导致匹配失败。
fn allow_asset_root(app: &AppHandle, root: &Path) {
  let scope = app.asset_protocol_scope();
  let resolved = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());

  if let Err(error) = scope.allow_directory(&resolved, true) {
    eprintln!("授权素材目录失败（{}）：{error}", resolved.display());
  }
  if resolved != root {
    let _ = scope.allow_directory(root, true);
  }
}

#[tauri::command]
fn scan_library(app: AppHandle, resource_root: String) -> Result<LibraryIndexPayload, String> {
  let root = PathBuf::from(resource_root);
  if !root.exists() {
    return Ok(LibraryIndexPayload {
      images: Vec::new(),
      videos: Vec::new(),
      games: Vec::new(),
      comics: Vec::new(),
      screenshots: Vec::new(),
      music: Vec::new(),
      live2d: Vec::new(),
      novels: Vec::new(),
    });
  }

  // 卡片、封面、漫画页、音频都要通过 asset 协议读取，扫描前先授权该目录
  allow_asset_root(&app, &root);

  let metadata = load_library_metadata(&app, &root)?;

  let mut index = LibraryIndexPayload {
    images: scan_category(&root, "images", &metadata)?,
    videos: scan_category(&root, "videos", &metadata)?,
    games: scan_category(&root, "games", &metadata)?,
    comics: scan_category(&root, "comics", &metadata)?,
    screenshots: scan_category(&root, "screenshots", &metadata)?,
    music: scan_category(&root, "music", &metadata)?,
    live2d: scan_category(&root, "live2d", &metadata)?,
    novels: scan_category(&root, "novels", &metadata)?,
  };

  attach_cover_thumbnails(&app, &mut index);

  Ok(index)
}

/// 计算缩略图缓存键：源文件绝对路径 + 修改时间 + 文件大小。
/// 三者任一变化都会生成新键，旧缓存自动失效（不做主动清理，重启后按新键重建）。
fn thumbnail_cache_key(path: &Path) -> String {
  let mut bytes = path.to_string_lossy().as_bytes().to_vec();
  if let Ok(metadata) = fs::metadata(path) {
    if let Ok(modified) = metadata.modified() {
      if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
        bytes.extend_from_slice(&duration.as_secs().to_le_bytes());
      }
    }
    bytes.extend_from_slice(&metadata.len().to_le_bytes());
  }

  // FNV-1a 64bit：稳定且无需额外依赖，跨进程/跨版本结果一致
  let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
  for byte in bytes {
    hash ^= byte as u64;
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
  }

  format!("{hash:016x}")
}

/// 该扩展名的图片是否可能带透明通道（决定缩略图编码成 PNG 还是 JPEG）
fn may_have_alpha(path: &Path) -> bool {
  path
    .extension()
    .and_then(|value| value.to_str())
    .map(|extension| {
      matches!(
        extension.to_ascii_lowercase().as_str(),
        "png" | "gif" | "webp"
      )
    })
    .unwrap_or(false)
}

/// 缩略图里是否真的存在不透明以外的像素。
/// 很多 .png 其实是全不透明的照片，这种没必要付 PNG 的体积代价，可以安全地压成 JPEG。
fn has_transparent_pixels(image: &image::DynamicImage) -> bool {
  if !image.color().has_alpha() {
    return false;
  }

  image.to_rgba8().pixels().any(|pixel| pixel.0[3] < 255)
}

/// 生成（或命中缓存）一张封面缩略图，返回可直接交给前端加载的路径。
/// 任何失败都返回 None，由调用方回退到原图，保证不会因为缩略图问题丢失封面。
fn ensure_cover_thumbnail(cache_dir: &Path, source: &Path) -> Option<PathBuf> {
  if !source.is_file() {
    return None;
  }

  // 原图本来就比缩略图还小就直接复用，省掉一次无意义的重编码
  let (width, height) = image::image_dimensions(source).ok()?;
  if width.max(height) <= THUMBNAIL_MAX_SIZE {
    return Some(source.to_path_buf());
  }

  let key = thumbnail_cache_key(source);
  // 编码格式要解码后才知道（取决于是否真有透明像素），所以两种后缀都查一遍
  for extension in ["jpg", "png"] {
    let candidate = cache_dir.join(format!("{key}.{extension}"));
    if candidate.is_file() {
      return Some(candidate);
    }
  }

  let decoded = image::open(source).ok()?;
  let thumbnail = decoded.thumbnail(THUMBNAIL_MAX_SIZE, THUMBNAIL_MAX_SIZE);

  // 只有确实带透明像素时才保留 PNG，其余一律 JPEG：
  // 同尺寸下 PNG 缩略图约为 JPEG 的 5 倍体积，解码也更慢，列表页没必要付这个成本。
  let keep_alpha = may_have_alpha(source) && has_transparent_pixels(&thumbnail);
  let extension = if keep_alpha { "png" } else { "jpg" };
  let target = cache_dir.join(format!("{key}.{extension}"));

  // 先写临时文件再改名：多线程同时生成同一张图时，避免前端读到只写了一半的文件
  let temp = cache_dir.join(format!("{key}.{}.tmp", std::process::id()));
  let encoded = if keep_alpha {
    thumbnail.save_with_format(&temp, image::ImageFormat::Png).is_ok()
  } else {
    match fs::File::create(&temp) {
      Ok(mut file) => {
        // JPEG 不支持透明通道，统一转成 RGB 再编码，避免编码器拒绝 RGBA 输入
        let rgb = thumbnail.to_rgb8();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, 82);
        encoder.encode_image(&rgb).is_ok()
      }
      Err(_) => false,
    }
  };

  if !encoded {
    let _ = fs::remove_file(&temp);
    return None;
  }

  if fs::rename(&temp, &target).is_err() {
    let _ = fs::remove_file(&temp);
    // Windows 下 rename 不会覆盖已存在的文件：若另一个线程刚好写好了同一张，直接复用它
    return target.is_file().then_some(target);
  }

  Some(target)
}

/// 为整库卡片的封面生成缩略图（有界并发），写回 `cover_thumb_path`。
/// 只在扫描结束后统一做一次，避免在遍历目录时同步阻塞。
fn attach_cover_thumbnails(app: &AppHandle, index: &mut LibraryIndexPayload) {
  let Ok(cache_dir) = app
    .path()
    .app_data_dir()
    .map(|directory| directory.join(THUMBNAIL_DIR_NAME))
  else {
    return;
  };

  if fs::create_dir_all(&cache_dir).is_err() {
    return;
  }

  // 顺序固定，保证 job 下标能映射回具体条目
  let mut lists: Vec<&mut Vec<LibraryItemPayload>> = vec![
    &mut index.images,
    &mut index.videos,
    &mut index.games,
    &mut index.comics,
    &mut index.screenshots,
    &mut index.music,
    &mut index.live2d,
  ];

  let mut jobs: Vec<(usize, usize, PathBuf)> = Vec::new();
  for (list_index, items) in lists.iter().enumerate() {
    for (item_index, item) in items.iter().enumerate() {
      let Some(cover) = item.cover_path.as_ref() else {
        continue;
      };
      jobs.push((list_index, item_index, PathBuf::from(cover)));
    }
  }

  if jobs.is_empty() {
    return;
  }

  let results: Mutex<Vec<(usize, Option<PathBuf>)>> = Mutex::new(Vec::with_capacity(jobs.len()));
  let cursor = AtomicUsize::new(0);
  let worker_count = std::thread::available_parallelism()
    .map(|value| value.get())
    .unwrap_or(4)
    .clamp(1, 8);

  std::thread::scope(|scope| {
    for _ in 0..worker_count {
      scope.spawn(|| loop {
        let job_index = cursor.fetch_add(1, Ordering::Relaxed);
        let Some((_, _, source)) = jobs.get(job_index) else {
          break;
        };

        let thumbnail = ensure_cover_thumbnail(&cache_dir, source);
        results.lock().unwrap().push((job_index, thumbnail));
      });
    }
  });

  let Ok(results) = results.into_inner() else {
    return;
  };

  for (job_index, thumbnail) in results {
    let Some((list_index, item_index, source)) = jobs.get(job_index) else {
      continue;
    };
    let Some(thumbnail) = thumbnail else {
      continue;
    };
    // 原图本身已足够小时 ensure 会原样返回它，此时保持字段为空让前端直接复用 cover_path
    if thumbnail == *source {
      continue;
    }

    lists[*list_index][*item_index].cover_thumb_path = Some(path_to_string(thumbnail));
  }
}

/// 解析启动时的资源根目录：现有值有效则沿用，否则回退到可移植目录
/// （exe 同级的 library），保证换电脑/换盘符后仍能定位素材库。
#[tauri::command]
fn resolve_initial_resource_root(app: AppHandle, current: String) -> Result<String, String> {
  if !current.trim().is_empty() && Path::new(&current).exists() {
    allow_asset_root(&app, Path::new(&current));
    return Ok(current);
  }

  let exe = env::current_exe().map_err(|error| error.to_string())?;
  let dir = exe
    .parent()
    .ok_or_else(|| "无法定位程序所在目录".to_string())?;

  let fallback = dir.join("library");
  allow_asset_root(&app, &fallback);
  Ok(fallback.to_string_lossy().into_owned())
}

#[tauri::command]
fn save_library_metadata(
  app: AppHandle,
  resource_root: String,
  category: String,
  item_id: String,
  title: String,
  summary: String,
  alt_name: String,
  _adult: Option<bool>,
  rating: Option<u8>,
  tags: Option<Vec<String>>,
) -> Result<(), String> {
  let root = PathBuf::from(resource_root);
  let mut metadata = load_library_metadata(&app, &root)?;
  let key = format!("{category}/{item_id}");
  let rating = rating.map(|value| value.min(2));
  let tags = tags.map(normalize_tags);

  metadata.insert(
    key,
    LibraryMetadataEntry {
      title: normalize_metadata_value(title),
      summary: normalize_metadata_value(summary),
      // 同步写旧字段，保证旧版本/其他读取路径一致
      adult: Some(rating.unwrap_or(0) >= 2),
      rating,
      tags,
      alt_name: normalize_metadata_value(alt_name),
      launch_path: None,
    },
  );

  write_library_metadata(&app, &root, &metadata)
}

/// 拖拽添加：把拖入的文件/文件夹复制到素材库对应分类下。
/// 分组文件夹按分类前缀+序号顺序命名（videos→video_N、images→img_N、games→game_N）；
/// display_name 作为展示名单独写入 metadata（只影响卡片标题，不影响文件夹名）。
/// target_group_id 有值时并入该已有条目（用于给视频追加剧集），不改动其标题/分级。
#[tauri::command]
fn add_library_items(
  app: AppHandle,
  resource_root: String,
  category: String,
  drop_paths: Vec<String>,
  display_name: Option<String>,
  rating: Option<u8>,
  target_group_id: Option<String>,
) -> Result<Vec<String>, String> {
  let root = PathBuf::from(&resource_root);
  let category_dir = root.join(&category);
  fs::create_dir_all(&category_dir).map_err(|error| error.to_string())?;

  let display_name = display_name
    .as_deref()
    .map(str::trim)
    .filter(|name| !name.is_empty())
    .map(str::to_string);

  // target_group_id 有值时并入已有条目（例如给某个视频追加剧集），否则新建一个分组
  let (group_dir, is_existing) = match target_group_id
    .as_deref()
    .map(str::trim)
    .filter(|value| !value.is_empty())
  {
    Some(group_id) => {
      let existing = category_dir.join(group_id);
      if !existing.is_dir() {
        return Err(format!("目标条目不存在：{group_id}"));
      }
      (existing, true)
    }
    None => (next_sequential_group_dir(&category_dir, &category), false),
  };

  // 所有拖入项合并进这一个分组
  let source_dir = group_dir.join("source");
  fs::create_dir_all(&source_dir).map_err(|error| error.to_string())?;

  for path in &drop_paths {
    let source = PathBuf::from(path);
    if !source.exists() {
      continue;
    }

    if source.is_dir() {
      if category == "novels" {
        // 小说目录里常有 .chapters / .source 这类隐藏缓存，跳过它们只复制正文
        copy_visible_dir_contents(&source, &source_dir).map_err(|error| error.to_string())?;
      } else {
        copy_dir_contents(&source, &source_dir).map_err(|error| error.to_string())?;
      }
    } else if let Some(file_name) = source.file_name() {
      fs::copy(&source, source_dir.join(file_name)).map_err(|error| error.to_string())?;
    }
  }

  // 小说有约定的素材格式：封面.jpg + 简介.json，导入时自动归位并写进 metadata
  // 并入已有条目时不重复解析，避免覆盖原有标题/简介
  let (novel_title, novel_summary, novel_tags) = if category == "novels" && !is_existing {
    ingest_novel_extras(&group_dir, &source_dir)?
  } else {
    (None, None, None)
  };

  let group_id = group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();

  let final_title = display_name.or(novel_title);

  // 展示名与默认分级写入 metadata，与文件夹名解耦。
  // 分级由前端按「当前显示范围」传入：全年龄模式→0，R15 模式→1，18+ 模式→2。
  // 并入已有条目时保持原 metadata 不变（不覆盖它的标题与分级）。
  if !is_existing && (final_title.is_some() || rating.is_some() || novel_summary.is_some()) {
    let mut metadata = load_library_metadata(&app, &root)?;
    metadata.insert(
      format!("{category}/{group_id}"),
      LibraryMetadataEntry {
        title: final_title,
        summary: novel_summary,
        adult: rating.map(|value| value >= 2),
        rating,
        tags: novel_tags,
        alt_name: None,
        launch_path: None,
      },
    );
    write_library_metadata(&app, &root, &metadata)?;
  }

  Ok(vec![group_id])
}

/// 处理小说素材：把 封面.jpg 移到 cover/，解析 简介.json 得到标题/简介/标签。
/// 返回 (title, summary, tags)；素材不存在时全为 None。
fn ingest_novel_extras(
  group_dir: &Path,
  source_dir: &Path,
) -> Result<(Option<String>, Option<String>, Option<Vec<String>>), String> {
  // 封面：封面.jpg / 封面.png → cover/cover.<ext>
  let cover_dir = group_dir.join("cover");
  let mut cover_found = false;
  if let Ok(entries) = fs::read_dir(source_dir) {
    for entry in entries.flatten() {
      let path = entry.path();
      if !path.is_file() || !has_extension(&path, IMAGE_EXTENSIONS) {
        continue;
      }
      let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
      if !matches!(stem, "封面" | "cover" | "Cover") {
        continue;
      }
      let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("jpg");
      fs::create_dir_all(&cover_dir).map_err(|error| error.to_string())?;
      let target = cover_dir.join(format!("cover.{extension}"));
      fs::rename(&path, &target).or_else(|_| fs::copy(&path, &target).map(|_| ()))
        .map_err(|error| error.to_string())?;
      if path.exists() && path != target {
        let _ = fs::remove_file(&path);
      }
      cover_found = true;
      break;
    }
  }
  let _ = cover_found;

  // 简介：简介.json / intro.json
  let mut info_path: Option<PathBuf> = None;
  if let Ok(entries) = fs::read_dir(source_dir) {
    for entry in entries.flatten() {
      let path = entry.path();
      if !path.is_file() || !has_extension(&path, &["json"]) {
        continue;
      }
      let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
      if matches!(stem, "简介" | "intro" | "info") {
        info_path = Some(path);
        break;
      }
    }
  }

  let Some(info_path) = info_path else {
    return Ok((None, None, None));
  };
  let bytes = fs::read(&info_path).map_err(|error| error.to_string())?;
  let info: serde_json::Value = match serde_json::from_slice(&bytes) {
    Ok(value) => value,
    Err(_) => return Ok((None, None, None)),
  };
  let field = |key: &str| -> Option<String> {
    info
      .get(key)
      .and_then(|value| value.as_str())
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .map(str::to_string)
  };

  let title = field("title");
  let author = field("author");
  let kind = field("category");
  let status = field("status");
  let intro = field("intro");

  let summary = {
    let mut head: Vec<String> = Vec::new();
    if let Some(author) = author.clone() {
      head.push(author);
    }
    if let Some(kind) = kind.clone() {
      head.push(kind);
    }
    if let Some(status) = status.clone() {
      head.push(status);
    }
    match (head.is_empty(), intro) {
      (true, None) => None,
      (true, Some(intro)) => Some(intro),
      (false, None) => Some(head.join(" · ")),
      (false, Some(intro)) => Some(format!("{} — {}", head.join(" · "), intro)),
    }
  };

  let mut tags: Vec<String> = vec!["小说".to_string()];
  for value in [author, kind, status].into_iter().flatten() {
    if !tags.iter().any(|existing| existing == &value) {
      tags.push(value);
    }
  }

  Ok((title, summary, Some(tags)))
}

/// 添加漫画章节：把拖入的 zip/文件夹/图片解压归入某本漫画的某个章节。
/// 目录结构：comics/comic_N/source/chXX/（comic_N = 一本漫画，chXX = 第几章）
/// - target_group_id 为 None 时新建一本漫画（comic_N），否则加入已有漫画
/// - zip/rar/7z 用系统 bsdtar（tar.exe）解压，非压缩包直接复制
/// - display_name 作为漫画标题写入 metadata（仅新建时）
#[tauri::command]
fn add_comic_chapter(
  app: AppHandle,
  resource_root: String,
  drop_paths: Vec<String>,
  chapter_number: u32,
  target_group_id: Option<String>,
  display_name: Option<String>,
  rating: Option<u8>,
) -> Result<Vec<String>, String> {
  let root = PathBuf::from(&resource_root);
  let comics_dir = root.join("comics");
  fs::create_dir_all(&comics_dir).map_err(|error| error.to_string())?;

  // 确定目标漫画组：已有则复用，否则新建 comic_N
  let group_dir = if let Some(group_id) = target_group_id.as_deref() {
    let existing = comics_dir.join(group_id);
    if !existing.is_dir() {
      return Err(format!("目标漫画不存在：{group_id}"));
    }
    existing
  } else {
    let created = next_sequential_group_dir(&comics_dir, "comics");
    fs::create_dir_all(&created).map_err(|error| error.to_string())?;
    created
  };

  let source_dir = group_dir.join("source");
  fs::create_dir_all(&source_dir).map_err(|error| error.to_string())?;

  // 章节目录：chXX（两位数字，超出自动增长）
  let chapter_dir_name = format!("ch{chapter_number:02}");
  let chapter_dir = source_dir.join(&chapter_dir_name);
  if chapter_dir.exists() {
    return Err(format!("该漫画已存在章节 {chapter_dir_name}"));
  }
  fs::create_dir_all(&chapter_dir).map_err(|error| error.to_string())?;

  for path in &drop_paths {
    let source = PathBuf::from(path);
    if !source.exists() {
      continue;
    }

    if source.is_file() && is_archive(&source) {
      extract_archive(&source, &chapter_dir)?;
    } else if source.is_dir() {
      copy_dir_contents(&source, &chapter_dir).map_err(|error| error.to_string())?;
    } else if let Some(file_name) = source.file_name() {
      fs::copy(&source, chapter_dir.join(file_name)).map_err(|error| error.to_string())?;
    }
  }

  let group_id = group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();

  // 新建漫画时写入展示名；加入已有漫画不改标题
  if target_group_id.is_none() {
    let trimmed_name = display_name
      .as_deref()
      .map(str::trim)
      .filter(|name| !name.is_empty())
      .map(str::to_string);

    // 新建漫画时写入标题与默认分级（分级跟随前端的当前显示范围）
    if trimmed_name.is_some() || rating.is_some() {
      let mut metadata = load_library_metadata(&app, &root)?;
      metadata.insert(
        format!("comics/{group_id}"),
        LibraryMetadataEntry {
          title: trimmed_name,
          summary: None,
          adult: rating.map(|value| value >= 2),
          rating,
          tags: None,
          alt_name: None,
          launch_path: None,
        },
      );
      write_library_metadata(&app, &root, &metadata)?;
    }
  }

  Ok(vec![group_id])
}

fn is_archive(path: &Path) -> bool {
  path.extension()
    .and_then(|value| value.to_str())
    .map(|extension| {
      let lowercase = extension.to_ascii_lowercase();
      matches!(lowercase.as_str(), "zip" | "rar" | "7z" | "cbz" | "cbr" | "cb7")
    })
    .unwrap_or(false)
}

/// 用系统 bsdtar 解压压缩包到目标目录（Windows 自带 tar.exe，支持 zip/rar/7z）
fn extract_archive(archive: &Path, target_dir: &Path) -> Result<(), String> {
  let status = std::process::Command::new("tar")
    .arg("-xf")
    .arg(archive)
    .arg("-C")
    .arg(target_dir)
    .status()
    .map_err(|error| format!("调用解压程序失败：{error}"))?;

  if !status.success() {
    return Err(format!("解压失败：{}", archive.display()));
  }

  Ok(())
}

/// 漫画阅读器：返回某本漫画的章节列表与每章的图片路径（自然排序）
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ComicChapterPayload {
  name: String,
  images: Vec<String>,
  /// 与原图一一对应的翻译页路径（无翻译则为 None）
  translated_images: Vec<Option<String>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ComicPagesPayload {
  group_id: String,
  title: String,
  alt_name: Option<String>,
  summary: Option<String>,
  rating: u8,
  tags: Vec<String>,
  chapters: Vec<ComicChapterPayload>,
}

#[tauri::command]
fn scan_comic_pages(
  app: AppHandle,
  resource_root: String,
  group_id: String,
) -> Result<ComicPagesPayload, String> {
  let root = PathBuf::from(&resource_root);
  let group_dir = root.join("comics").join(&group_id);
  if !group_dir.is_dir() {
    return Err(format!("漫画不存在：{group_id}"));
  }

  let metadata = load_library_metadata(&app, &root)?;
  let metadata_entry = metadata
    .get(&format!("comics/{group_id}"))
    .cloned()
    .unwrap_or_default();

  let source_dir = group_dir.join("source");
  let translated_root = group_dir.join("translated");
  let mut chapters = Vec::new();
  if source_dir.is_dir() {
    let mut chapter_dirs = read_directories_sorted(&source_dir)?;
    chapter_dirs.sort_by(|left, right| natural_compare_paths(left, right));

    for chapter_dir in chapter_dirs {
      let name = chapter_dir
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_string();
      let mut images = collect_matching_files(&chapter_dir, IMAGE_EXTENSIONS, 6);
      images.sort_by(|left, right| natural_compare_paths(left, right));
      if images.is_empty() {
        continue;
      }
      // 翻译页：与原图同名的 .png，位于 translated/<章>/ 下，与原图一一对应
      let translated_dir = translated_root.join(&name);
      let mut translated_images = Vec::with_capacity(images.len());
      for image in &images {
        let stem = image.file_stem().and_then(|value| value.to_str()).unwrap_or_default();
        let candidate = translated_dir.join(format!("{stem}.png"));
        translated_images.push(if candidate.is_file() {
          Some(path_to_string(candidate))
        } else {
          None
        });
      }
      chapters.push(ComicChapterPayload {
        name,
        images: images.into_iter().map(path_to_string).collect(),
        translated_images,
      });
    }
  }

  Ok(ComicPagesPayload {
    group_id: group_id.clone(),
    title: metadata_entry.title.clone().unwrap_or_else(|| group_id.clone()),
    alt_name: metadata_entry.alt_name.clone(),
    summary: metadata_entry.summary.clone(),
    rating: rating_of(&metadata_entry),
    tags: tags_of(&metadata_entry),
    chapters,
  })
}

/// 图片阅读器：把某个非漫画分类（images 等）的 source 目录当成单个“章节”返回
#[tauri::command]
fn scan_image_pages(
  app: AppHandle,
  resource_root: String,
  category: String,
  group_id: String,
) -> Result<ComicPagesPayload, String> {
  let root = PathBuf::from(&resource_root);
  let group_dir = root.join(&category).join(&group_id);
  if !group_dir.is_dir() {
    return Err(format!("条目不存在：{group_id}"));
  }

  let metadata = load_library_metadata(&app, &root)?;
  let metadata_entry = metadata
    .get(&format!("{category}/{group_id}"))
    .cloned()
    .unwrap_or_default();

  let source_dir = group_dir.join("source");
  let mut images = if source_dir.is_dir() {
    collect_matching_files(&source_dir, IMAGE_EXTENSIONS, 6)
  } else {
    Vec::new()
  };
  images.sort_by(|left, right| natural_compare_paths(left, right));

  let translated_images = vec![None; images.len()];
  let chapters = vec![ComicChapterPayload {
    name: group_id.clone(),
    images: images.into_iter().map(path_to_string).collect(),
    translated_images,
  }];

  Ok(ComicPagesPayload {
    group_id: group_id.clone(),
    title: metadata_entry.title.clone().unwrap_or_else(|| group_id.clone()),
    alt_name: metadata_entry.alt_name.clone(),
    summary: metadata_entry.summary.clone(),
    rating: rating_of(&metadata_entry),
    tags: tags_of(&metadata_entry),
    chapters,
  })
}

/// 读取任意文件为 base64（翻译编辑器用：前端 canvas 合成需要原图像素，直接用 data URL 避免画布污染）
#[tauri::command]
fn read_image_base64(path: String) -> Result<String, String> {
  let bytes = fs::read(&path).map_err(|error| format!("读取文件失败：{path}（{error}）"))?;
  Ok(encode_base64(&bytes))
}

/// 删除某一页的翻译图，整页恢复为原图（reader 的“翻译”模式会回退到原图）
#[tauri::command]
fn delete_comic_translation(
  resource_root: String,
  group_id: String,
  chapter_name: String,
  page_name: String,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let stem = Path::new(&page_name)
    .file_stem()
    .and_then(|value| value.to_str())
    .unwrap_or("page");
  let path = root
    .join("comics")
    .join(&group_id)
    .join("translated")
    .join(&chapter_name)
    .join(format!("{stem}.png"));
  if path.is_file() {
    fs::remove_file(&path).map_err(|error| error.to_string())?;
  }
  Ok(())
}

/// 保存某一页的翻译版（前端 canvas 合成后的整页 PNG）。
/// 存到 comics/<group_id>/translated/<chapter_name>/<page_stem>.png，与原图同名、不覆盖原图。
#[tauri::command]
fn save_comic_translation(
  resource_root: String,
  group_id: String,
  chapter_name: String,
  page_name: String,
  image_data: String,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let translated_dir = root
    .join("comics")
    .join(&group_id)
    .join("translated")
    .join(&chapter_name);
  fs::create_dir_all(&translated_dir).map_err(|error| error.to_string())?;

  // page_name 是原图文件名（如 00001.jpg），取 stem 作翻译版文件名，固定 .png
  let stem = Path::new(&page_name)
    .file_stem()
    .and_then(|value| value.to_str())
    .unwrap_or("page")
    .to_string();
  let bytes = decode_base64(&image_data)?;
  fs::write(translated_dir.join(format!("{stem}.png")), bytes).map_err(|error| error.to_string())?;

  Ok(())
}

/// 重命名漫画章节文件夹（用于章节号填错后修正）：chXX → chYY
#[tauri::command]
fn rename_comic_chapter(
  resource_root: String,
  group_id: String,
  chapter_name: String,
  new_chapter_number: u32,
) -> Result<(), String> {
  if new_chapter_number == 0 || new_chapter_number > 9999 {
    return Err(format!("无效章节号：{new_chapter_number}"));
  }
  let root = PathBuf::from(&resource_root);
  let source_dir = root.join("comics").join(&group_id).join("source");
  if !source_dir.is_dir() {
    return Err(format!("漫画不存在：{group_id}"));
  }
  let from = source_dir.join(&chapter_name);
  if !from.is_dir() {
    return Err(format!("章节不存在：{chapter_name}"));
  }
  let new_name = format!("ch{new_chapter_number:02}");
  let to = source_dir.join(&new_name);
  if to.exists() {
    return Err(format!("章节 {new_name} 已存在，无法覆盖"));
  }
  fs::rename(&from, &to).map_err(|error| error.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChapterRenameRequest {
  chapter_name: String,
  new_chapter_number: u32,
}

/// 批量调整章节号：支持链式/环式交换（3换5、5换3 或 3换5、5换2 同时提交）。
/// 冲突时自动用临时名中转，真冲突（目标存在且本轮不移走）才报错。
#[tauri::command]
fn reorder_comic_chapters(
  resource_root: String,
  group_id: String,
  changes: Vec<ChapterRenameRequest>,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let source_dir = root.join("comics").join(&group_id).join("source");
  if !source_dir.is_dir() {
    return Err(format!("漫画不存在：{group_id}"));
  }

  // 收集实际需要改名的操作 (from, to_name)
  let mut ops: Vec<(PathBuf, String)> = Vec::new();
  for change in &changes {
    let Some(current_number) = chapter_number_from_name(&change.chapter_name) else {
      continue; // 非 chXX 格式不支持改号
    };
    let new_number = change.new_chapter_number;
    if new_number == 0 || new_number > 9999 {
      return Err(format!("无效章节号：{new_number}"));
    }
    if new_number == current_number {
      continue;
    }
    let from = source_dir.join(&change.chapter_name);
    if !from.is_dir() {
      return Err(format!("章节不存在：{}", change.chapter_name));
    }
    ops.push((from, format!("ch{new_number:02}")));
  }
  if ops.is_empty() {
    return Ok(());
  }

  // 静态冲突检测：目标已存在 且 不是本轮要移走的源 → 真冲突
  let sources: std::collections::HashSet<String> = ops
    .iter()
    .filter_map(|(from, _)| from.file_name().map(|name| name.to_string_lossy().to_string()))
    .collect();
  for (_, to_name) in &ops {
    if source_dir.join(to_name).exists() && !sources.contains(to_name) {
      return Err(format!("章节 {to_name} 已存在，无法覆盖"));
    }
  }

  // 贪心执行：目标空闲就移；全部卡住（成环）则把第一个源临时改名腾出
  let mut pending = ops;
  let mut swap_index = 0usize;
  let max_rounds = pending.len() * 3 + 8;
  let mut rounds = 0;
  while !pending.is_empty() {
    rounds += 1;
    if rounds > max_rounds {
      return Err("章节号调整冲突无法自动解决，请分步修改".to_string());
    }
    let mut progressed = false;
    let mut index = 0;
    while index < pending.len() {
      let (from, to_name) = &pending[index];
      let to = source_dir.join(to_name);
      if !to.exists() {
        fs::rename(from, &to).map_err(|error| error.to_string())?;
        pending.remove(index);
        progressed = true;
      } else {
        index += 1;
      }
    }
    if pending.is_empty() {
      break;
    }
    if !progressed {
      // 环：把第一个操作的源移到临时名，腾出位置后重试
      let (from, to_name) = pending.remove(0);
      loop {
        let tmp_name = format!(".catlib_swap_{swap_index}");
        swap_index += 1;
        let tmp = source_dir.join(&tmp_name);
        if !tmp.exists() {
          fs::rename(&from, &tmp).map_err(|error| error.to_string())?;
          pending.push((tmp, to_name));
          break;
        }
      }
    }
  }
  Ok(())
}

fn chapter_number_from_name(name: &str) -> Option<u32> {
  name
    .to_ascii_lowercase()
    .strip_prefix("ch")
    .and_then(|rest| rest.parse::<u32>().ok())
}

/// 把某本漫画的一个章节移出，成为一本独立的新漫画（用于误放进来的章节）。
/// 返回新漫画的 group id。
#[tauri::command]
fn extract_comic_chapter(
  app: AppHandle,
  resource_root: String,
  group_id: String,
  chapter_name: String,
  display_name: Option<String>,
) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let comics_dir = root.join("comics");
  let source_dir = comics_dir.join(&group_id).join("source");
  if !source_dir.is_dir() {
    return Err(format!("漫画不存在：{group_id}"));
  }
  let chapter_dir = source_dir.join(&chapter_name);
  if !chapter_dir.is_dir() {
    return Err(format!("章节不存在：{chapter_name}"));
  }

  let new_group_dir = next_sequential_group_dir(&comics_dir, "comics");
  let new_source_dir = new_group_dir.join("source");
  fs::create_dir_all(&new_source_dir).map_err(|error| error.to_string())?;

  fs::rename(&chapter_dir, new_source_dir.join(&chapter_name)).map_err(|error| error.to_string())?;

  let new_group_id = new_group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();

  // 标题：优先 display_name，否则沿用原漫画标题
  let mut metadata = load_library_metadata(&app, &root)?;
  let fallback_title = metadata
    .get(&format!("comics/{group_id}"))
    .and_then(|entry| entry.title.clone())
    .unwrap_or_else(|| new_group_id.clone());
  let title = display_name
    .as_deref()
    .map(str::trim)
    .filter(|name| !name.is_empty())
    .map(str::to_string)
    .unwrap_or(fallback_title);
  // 拆出来的新漫画沿用原漫画的分级，避免把 18+ 内容拆成「全年龄」
  let inherited_rating = metadata
    .get(&format!("comics/{group_id}"))
    .map(rating_of)
    .unwrap_or(0);

  metadata.insert(
    format!("comics/{new_group_id}"),
    LibraryMetadataEntry {
      title: Some(title),
      summary: None,
      adult: Some(inherited_rating >= 2),
      rating: Some(inherited_rating),
      tags: None,
      alt_name: None,
      launch_path: None,
    },
  );
  write_library_metadata(&app, &root, &metadata)?;

  Ok(new_group_id)
}

/// 删除漫画的某一章（整个章节文件夹，不可恢复）
#[tauri::command]
fn delete_comic_chapter(
  resource_root: String,
  group_id: String,
  chapter_name: String,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let source_dir = root.join("comics").join(&group_id).join("source");
  if !source_dir.is_dir() {
    return Err(format!("漫画不存在：{group_id}"));
  }
  let chapter_dir = source_dir.join(&chapter_name);
  if !chapter_dir.is_dir() {
    return Err(format!("章节不存在：{chapter_name}"));
  }
  fs::remove_dir_all(&chapter_dir).map_err(|error| error.to_string())
}

/// 删除某个分类下的整个条目（文件夹 + metadata），不可恢复
#[tauri::command]
fn delete_library_item(
  app: AppHandle,
  resource_root: String,
  category: String,
  item_id: String,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let item_dir = root.join(&category).join(&item_id);
  if !item_dir.exists() {
    return Err(format!("条目不存在：{item_id}"));
  }
  fs::remove_dir_all(&item_dir).map_err(|error| error.to_string())?;
  let mut metadata = load_library_metadata(&app, &root)?;
  metadata.remove(&format!("{category}/{item_id}"));
  write_library_metadata(&app, &root, &metadata)
}

/// 游戏封面图输入（前端文件选择后 base64 上传）
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CoverImageInput {
  name: String,
  data: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MusicTrackPayload {
  name: String,
  path: String,
  relative_path: String,
  bucket: String,
  format: String,
}

/// 打开某个游戏条目的 source 目录（资源管理器）
#[tauri::command]
fn open_game_folder(resource_root: String, group_id: String) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let group_dir = root.join("games").join(&group_id);
  let source_dir = group_dir.join("source");
  let target = if source_dir.is_dir() { source_dir } else { group_dir };
  if !target.exists() {
    return Err(format!("目录不存在：{}", target.display()));
  }
  open_in_explorer(&target)
}

/// 目录是否为空（不存在也算空）
fn is_dir_empty(path: &Path) -> bool {
  fs::read_dir(path)
    .map(|mut entries| entries.next().is_none())
    .unwrap_or(true)
}

/// 新建游戏：优先按序号打开已有的空 game_N（source 为空），没有才新建并打开。
/// 返回 group_id。
#[tauri::command]
fn create_game_group(app: AppHandle, resource_root: String, rating: Option<u8>) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let games_dir = root.join("games");
  fs::create_dir_all(&games_dir).map_err(|error| error.to_string())?;

  // 1. 优先找已有的空分组，按序号从小到大打开第一个
  let mut empty_groups: Vec<(usize, PathBuf)> = Vec::new();
  if let Ok(entries) = fs::read_dir(&games_dir) {
    for entry in entries {
      let entry = match entry {
        Ok(entry) => entry,
        Err(_) => continue,
      };
      let path = entry.path();
      if !path.is_dir() {
        continue;
      }
      let name = entry.file_name().to_string_lossy().to_string();
      if !name.starts_with("game_") {
        continue;
      }
      let number_str = &name[5..];
      let number = match number_str.parse::<usize>() {
        Ok(number) => number,
        Err(_) => continue,
      };
      let source_dir = path.join("source");
      if !source_dir.exists() || is_dir_empty(&source_dir) {
        empty_groups.push((number, path));
      }
    }
  }

  if !empty_groups.is_empty() {
    empty_groups.sort_by(|left, right| left.0.cmp(&right.0));
    let group_path = empty_groups[0].1.clone();
    let source_dir = group_path.join("source");
    fs::create_dir_all(&source_dir).map_err(|error| error.to_string())?;
    open_in_explorer(&source_dir)?;
    let group_id = group_path
      .file_name()
      .and_then(|value| value.to_str())
      .unwrap_or_default()
      .to_string();
    return Ok(group_id);
  }

  // 2. 没有空的，新建
  let group_dir = next_sequential_group_dir(&games_dir, "games");
  let source_dir = group_dir.join("source");
  fs::create_dir_all(&source_dir).map_err(|error| error.to_string())?;
  let group_id = group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();
  write_initial_rating(&app, &root, &format!("games/{group_id}"), rating)?;
  open_in_explorer(&source_dir)?;
  Ok(group_id)
}

/// 用资源管理器打开目录（Windows）
fn open_in_explorer(path: &Path) -> Result<(), String> {
  #[cfg(windows)]
  {
    std::process::Command::new("explorer")
      .arg(path)
      .spawn()
      .map_err(|error| format!("打开文件夹失败：{error}"))?;
    Ok(())
  }
  #[cfg(not(windows))]
  {
    let _ = path;
    Err("当前平台不支持打开文件夹".to_string())
  }
}

/// 启动游戏：多情况分发。
/// - 网页游戏（html/htm）→ 默认浏览器打开
/// - .exe → 启动后尝试嵌入应用窗口（embed=true 且 Windows），失败回退独立窗口
/// - 其他 → 独立启动
#[tauri::command]
fn launch_game(
  app: AppHandle,
  resource_root: String,
  group_id: String,
  embed: bool,
) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let group_dir = root.join("games").join(&group_id);
  if !group_dir.is_dir() {
    return Err(format!("游戏不存在：{group_id}"));
  }

  // 1. 确定启动目标：metadata 绑定路径优先，否则自动探测
  let mut target: Option<PathBuf> = None;
  let metadata = load_library_metadata(&app, &root)?;
  if let Some(entry) = metadata.get(&format!("games/{group_id}")) {
    if let Some(path) = entry.launch_path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
      let bound = PathBuf::from(path);
      if bound.is_file() {
        target = Some(bound);
      }
    }
  }
  let target = match target {
    Some(path) => path,
    None => {
      let source_dir = group_dir.join("source");
      match collect_game_launchers(&source_dir).first() {
        Some(exe) => exe.clone(),
        None => return Err("未找到可执行文件（.exe），请手动绑定启动程序".to_string()),
      }
    }
  };

  // 2. 网页游戏：用默认浏览器打开
  if is_web_game(&target) {
    open_web_game(&target)?;
    return Ok(format!("已在浏览器打开：{}", target.display()));
  }

  // 3. 启动进程
  let child = launch_executable_spawn(&target)?;
  let pid = child.id();

  // 4. 尝试嵌入（Windows + 开关开启），失败回退独立窗口
  #[cfg(windows)]
  if embed {
    match embed_game_window(&app, pid) {
      Ok(()) => return Ok(format!("已启动并嵌入：{}", target.display())),
      Err(_) => return Ok(format!("已启动（独立窗口）：{}", target.display())),
    }
  }

  Ok(format!("已启动：{}", target.display()))
}

/// 手动绑定游戏的启动程序路径，写入 metadata
#[tauri::command]
fn bind_game_executable(
  app: AppHandle,
  resource_root: String,
  group_id: String,
  executable_path: String,
) -> Result<(), String> {
  let trimmed = executable_path.trim();
  let root = PathBuf::from(&resource_root);
  let mut metadata = load_library_metadata(&app, &root)?;
  let key = format!("games/{group_id}");
  let mut entry = metadata.get(&key).cloned().unwrap_or_default();
  if trimmed.is_empty() {
    // 传空路径 = 解绑，恢复自动探测
    entry.launch_path = None;
  } else {
    let bound = PathBuf::from(trimmed);
    if !bound.is_file() {
      return Err(format!("文件不存在：{trimmed}"));
    }
    entry.launch_path = Some(trimmed.to_string());
  }
  metadata.insert(key, entry);
  write_library_metadata(&app, &root, &metadata)
}

/// 列出游戏 source 目录下所有 .exe（手动绑定时的候选）
#[tauri::command]
fn find_game_executables(resource_root: String, group_id: String) -> Result<Vec<String>, String> {
  let root = PathBuf::from(&resource_root);
  let source_dir = root.join("games").join(&group_id).join("source");
  if !source_dir.is_dir() {
    return Ok(Vec::new());
  }
  Ok(collect_game_launchers(&source_dir).into_iter().map(path_to_string).collect())
}

/// 列出游戏封面（cover）目录下的所有图片
#[tauri::command]
fn list_game_covers(resource_root: String, group_id: String) -> Result<Vec<String>, String> {
  let root = PathBuf::from(&resource_root);
  let cover_dir = root.join("games").join(&group_id).join("cover");
  if !cover_dir.is_dir() {
    return Ok(Vec::new());
  }
  let mut images = collect_matching_files(&cover_dir, IMAGE_EXTENSIONS, 3);
  images.sort_by(|left, right| natural_compare_paths(left, right));
  Ok(images.into_iter().map(path_to_string).collect())
}

/// 添加游戏封面图（base64），写入 cover 目录，返回更新后的封面列表
#[tauri::command]
fn add_game_covers(
  resource_root: String,
  group_id: String,
  images: Vec<CoverImageInput>,
) -> Result<Vec<String>, String> {
  let root = PathBuf::from(&resource_root);
  let cover_dir = root.join("games").join(&group_id).join("cover");
  fs::create_dir_all(&cover_dir).map_err(|error| error.to_string())?;

  for image in &images {
    let bytes = decode_base64(&image.data)?;
    let name = sanitize_file_name(&image.name);
    let file_name = format!("{}_{}", now_timestamp(), name);
    fs::write(cover_dir.join(&file_name), bytes).map_err(|error| error.to_string())?;
  }

  list_game_covers(resource_root, group_id)
}

/// 删除某张游戏封面图，返回更新后的封面列表
#[tauri::command]
fn delete_game_cover(
  resource_root: String,
  group_id: String,
  image_path: String,
) -> Result<Vec<String>, String> {
  let root = PathBuf::from(&resource_root);
  let cover_dir = root.join("games").join(&group_id).join("cover");
  let file_name = Path::new(&image_path)
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default();
  let target = cover_dir.join(file_name);
  if target.is_file() {
    fs::remove_file(&target).map_err(|error| error.to_string())?;
  }
  list_game_covers(resource_root, group_id)
}

#[tauri::command]
fn list_music_tracks(resource_root: String, group_id: String) -> Result<Vec<MusicTrackPayload>, String> {
  let root = PathBuf::from(&resource_root);
  let source_dir = root.join("music").join(&group_id).join("source");
  let mut tracks = Vec::new();
  collect_music_tracks(&source_dir, &source_dir, &mut tracks)?;
  Ok(tracks)
}

#[tauri::command]
fn set_music_cover(
  resource_root: String,
  group_id: String,
  image: CoverImageInput,
) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let cover_dir = root.join("music").join(&group_id).join("cover");
  fs::create_dir_all(&cover_dir).map_err(|error| error.to_string())?;
  clear_cover_dir_images(&cover_dir)?;

  let bytes = decode_base64(&image.data)?;
  let file_name = format!("cover_{}_{}", now_timestamp(), sanitize_file_name(&image.name));
  let cover_path = cover_dir.join(file_name);
  fs::write(&cover_path, bytes).map_err(|error| error.to_string())?;
  Ok(path_to_string(cover_path))
}

#[tauri::command]
fn delete_music_cover(resource_root: String, group_id: String) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let cover_dir = root.join("music").join(&group_id).join("cover");
  if !cover_dir.exists() {
    return Ok(());
  }
  clear_cover_dir_images(&cover_dir)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoTrackPayload {
  name: String,
  path: String,
  relative_path: String,
}

/// 递归收集视频文件（自然排序），把一个视频条目当成「多集 / 多集选集」来播放
fn collect_video_tracks(
  source_dir: &Path,
  current_dir: &Path,
  out: &mut Vec<VideoTrackPayload>,
) -> Result<(), String> {
  if !current_dir.is_dir() {
    return Ok(());
  }

  let mut entries = fs::read_dir(current_dir)
    .map_err(|error| error.to_string())?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.path())
    .collect::<Vec<_>>();
  entries.sort_by(|left, right| natural_compare_paths(left, right));

  for entry in entries {
    if entry.is_dir() {
      collect_video_tracks(source_dir, &entry, out)?;
      continue;
    }

    if !entry.is_file() || !has_extension(&entry, VIDEO_EXTENSIONS) {
      continue;
    }

    let relative = entry
      .strip_prefix(source_dir)
      .unwrap_or(&entry)
      .to_string_lossy()
      .replace('\\', "/");

    out.push(VideoTrackPayload {
      name: entry
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default(),
      path: path_to_string(entry),
      relative_path: relative,
    });
  }

  Ok(())
}

/// 列出一个视频条目 source 目录下的全部视频文件（按剧集/集数自然排序）
#[tauri::command]
fn list_video_tracks(resource_root: String, group_id: String) -> Result<Vec<VideoTrackPayload>, String> {
  let root = PathBuf::from(&resource_root);
  let source_dir = root.join("videos").join(&group_id).join("source");
  let mut tracks = Vec::new();
  collect_video_tracks(&source_dir, &source_dir, &mut tracks)?;
  Ok(tracks)
}

/// 给视频条目设置封面（从图片库挑一张，写入 cover/）
#[tauri::command]
fn set_video_cover(
  resource_root: String,
  group_id: String,
  image: CoverImageInput,
) -> Result<String, String> {
  save_video_cover_checked(Path::new(&resource_root),&group_id,&image).map(path_to_string)
}

#[tauri::command]
fn delete_video_cover(resource_root: String, group_id: String) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let cover_dir = root.join("videos").join(&group_id).join("cover");
  if !cover_dir.exists() {
    return Ok(());
  }
  clear_cover_dir_images(&cover_dir)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NovelChapterPayload {
  name: String,
  path: String,
  relative_path: String,
  size: u64,
}

/// 递归收集小说文本文件（自然排序），一个条目下可以有多个章节文件
fn collect_novel_files(
  source_dir: &Path,
  current_dir: &Path,
  out: &mut Vec<NovelChapterPayload>,
) -> Result<(), String> {
  if !current_dir.is_dir() {
    return Ok(());
  }

  let mut entries = fs::read_dir(current_dir)
    .map_err(|error| error.to_string())?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.path())
    .collect::<Vec<_>>();
  entries.sort_by(|left, right| natural_compare_paths(left, right));

  for entry in entries {
    // 跳过 .chapters / .source 这类隐藏的缓存目录，它们不是正文章节
    let hidden = entry
      .file_name()
      .and_then(|name| name.to_str())
      .map(|name| name.starts_with('.'))
      .unwrap_or(false);
    if hidden {
      continue;
    }
    if entry.is_dir() {
      collect_novel_files(source_dir, &entry, out)?;
      continue;
    }

    if !entry.is_file() || !has_extension(&entry, NOVEL_EXTENSIONS) {
      continue;
    }

    let relative = entry
      .strip_prefix(source_dir)
      .unwrap_or(&entry)
      .to_string_lossy()
      .replace('\\', "/");
    let size = fs::metadata(&entry).map(|meta| meta.len()).unwrap_or(0);

    out.push(NovelChapterPayload {
      name: entry
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default(),
      path: path_to_string(entry),
      relative_path: relative,
      size,
    });
  }

  Ok(())
}

#[tauri::command]
fn list_novel_chapters(
  resource_root: String,
  group_id: String,
) -> Result<Vec<NovelChapterPayload>, String> {
  let root = PathBuf::from(&resource_root);
  let source_dir = root.join("novels").join(&group_id).join("source");
  let mut chapters = Vec::new();
  collect_novel_files(&source_dir, &source_dir, &mut chapters)?;
  Ok(chapters)
}

/// 读取小说正文：txt/md 直接解码；epub 解析出正文；zip 解出包内文本。
/// 纯文本单次上限 24MB，避免误拖入超大文件把界面卡死。
#[tauri::command]
fn read_novel_text(path: String) -> Result<String, String> {
  const MAX_BYTES: u64 = 24 * 1024 * 1024;

  let file_path = PathBuf::from(&path);
  if !file_path.is_file() {
    return Err("文件不存在".to_string());
  }
  if !has_extension(&file_path, NOVEL_EXTENSIONS) {
    return Err("不是支持的文本格式".to_string());
  }

  // epub / zip 都是压缩容器：解析出正文，不受原始文件体积限制
  //（epub 里插图能占几十 MB，但正文本身很小）
  if has_extension(&file_path, &["epub"]) {
    return read_epub_text(&file_path);
  }
  if has_extension(&file_path, &["zip"]) {
    return read_zip_text(&file_path);
  }

  let metadata = fs::metadata(&file_path).map_err(|error| error.to_string())?;
  if metadata.len() > MAX_BYTES {
    return Err("文件超过 24MB，暂不支持在应用内直接阅读".to_string());
  }

  let bytes = fs::read(&file_path).map_err(|error| error.to_string())?;
  Ok(decode_text_bytes(&bytes))
}

/// 文本解码：识别 BOM，其次尝试 UTF-8，最后回退 GB18030。
fn decode_text_bytes(bytes: &[u8]) -> String {
  if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
    return String::from_utf8_lossy(&bytes[3..]).into_owned();
  }
  if bytes.starts_with(&[0xFF, 0xFE]) {
    let (text, _, _) = encoding_rs::UTF_16LE.decode(&bytes[2..]);
    return text.into_owned();
  }
  if bytes.starts_with(&[0xFE, 0xFF]) {
    let (text, _, _) = encoding_rs::UTF_16BE.decode(&bytes[2..]);
    return text.into_owned();
  }

  match std::str::from_utf8(bytes) {
    Ok(text) => text.to_string(),
    Err(_) => {
      let (text, _, _) = encoding_rs::GB18030.decode(bytes);
      text.into_owned()
    }
  }
}

/// 从 zip 里按名读取条目的原始字节
fn zip_read_entry(archive: &mut zip::ZipArchive<fs::File>, name: &str) -> Option<Vec<u8>> {
  let mut entry = archive.by_name(name).ok()?;
  let mut buffer = Vec::new();
  entry.read_to_end(&mut buffer).ok()?;
  Some(buffer)
}

/// 按名读取 zip 条目；找不到时退回「以该名结尾」的模糊匹配（兼容大小写/路径写法差异）
fn zip_read_named(archive: &mut zip::ZipArchive<fs::File>, name: &str) -> Option<Vec<u8>> {
  if let Some(bytes) = zip_read_entry(archive, name) {
    return Some(bytes);
  }
  let target = name.to_ascii_lowercase();
  let mut matched: Option<String> = None;
  for index in 0..archive.len() {
    if let Ok(entry) = archive.by_index(index) {
      let entry_name = entry.name().to_string();
      if entry_name.to_ascii_lowercase().ends_with(&target) {
        matched = Some(entry_name);
        break;
      }
    }
  }
  matched.and_then(|entry_name| zip_read_entry(archive, &entry_name))
}

/// 从 XML 标签片段里取属性值（同时兼容单引号/双引号）
fn extract_attr(tag: &str, name: &str) -> Option<String> {
  for quote in ['"', '\''] {
    let needle = format!("{name}={quote}");
    if let Some(position) = tag.find(&needle) {
      let start = position + needle.len();
      if let Some(length) = tag[start..].find(quote) {
        return Some(tag[start..start + length].to_string());
      }
    }
  }
  None
}

/// 找出所有 `<name ...>` 开标签片段（name 后必须跟空白、'/' 或 '>'，避免 item 命中 itemref）
fn tag_snippets(xml: &str, name: &str) -> Vec<String> {
  let mut out = Vec::new();
  let needle = format!("<{name}");
  let mut cursor = 0usize;
  while let Some(offset) = xml[cursor..].find(&needle) {
    let start = cursor + offset;
    let after = xml[start + needle.len()..].chars().next();
    let is_this_tag = matches!(after, Some(character) if character.is_whitespace() || character == '/' || character == '>');
    let end = match xml[start..].find('>') {
      Some(length) => start + length + 1,
      None => break,
    };
    if is_this_tag {
      out.push(xml[start..end].to_string());
    }
    cursor = end;
  }
  out
}

/// 解析 EPUB：按 OPF spine 顺序把各章节 HTML 抽成纯文本
fn read_epub_text(path: &Path) -> Result<String, String> {
  let file = fs::File::open(path).map_err(|error| error.to_string())?;
  let mut archive =
    zip::ZipArchive::new(file).map_err(|error| format!("无法解析 EPUB：{error}"))?;

  // 1. container.xml 里拿到 OPF 路径
  let opf_name = zip_read_named(&mut archive, "META-INF/container.xml")
    .map(|bytes| decode_text_bytes(&bytes))
    .and_then(|xml| extract_attr(&xml, "full-path"))
    .unwrap_or_default();

  // 2. 解析 OPF 得到章节文件的排列顺序
  let mut order: Vec<String> = Vec::new();
  if !opf_name.is_empty() {
    if let Some(bytes) = zip_read_entry(&mut archive, &opf_name) {
      let opf = decode_text_bytes(&bytes);
      let base = opf_name
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default();
      order = epub_spine_order(&opf, &base);
    }
  }

  // 3. 兜底：OPF 解析不出顺序时，按自然顺序读取所有 html/xhtml
  if order.is_empty() {
    let mut candidates: Vec<String> = Vec::new();
    for index in 0..archive.len() {
      if let Ok(entry) = archive.by_index(index) {
        let name = entry.name().to_string();
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".xhtml") || lower.ends_with(".html") || lower.ends_with(".htm") {
          candidates.push(name);
        }
      }
    }
    candidates.sort_by(|left, right| natural_compare(left, right));
    order = candidates;
  }

  // 4. 逐个抽出正文
  let mut text = String::new();
  for name in order {
    let Some(bytes) = zip_read_entry(&mut archive, &name) else {
      continue;
    };
    let body = html_to_text(&decode_text_bytes(&bytes));
    let body = body.trim();
    if body.is_empty() {
      continue;
    }
    if !text.is_empty() {
      text.push_str("\n\n");
    }
    text.push_str(body);
  }

  if text.trim().is_empty() {
    return Err("这个 EPUB 里没有可提取的正文".to_string());
  }
  Ok(text)
}

/// 解析 OPF 的 spine 顺序，返回拼好目录前缀的章节文件相对路径
fn epub_spine_order(opf: &str, base: &str) -> Vec<String> {
  let mut manifest: HashMap<String, String> = HashMap::new();
  for item in tag_snippets(opf, "item") {
    if let (Some(id), Some(href)) = (extract_attr(&item, "id"), extract_attr(&item, "href")) {
      if !href.starts_with("http") {
        manifest.insert(id, href);
      }
    }
  }

  let mut order = Vec::new();
  for itemref in tag_snippets(opf, "itemref") {
    if let Some(idref) = extract_attr(&itemref, "idref") {
      if let Some(href) = manifest.get(&idref) {
        order.push(join_zip_path(base, href));
      }
    }
  }
  order
}

/// 拼接 zip 内部相对路径（'/' 分隔，处理 './' 与 '../'）
fn join_zip_path(base: &str, href: &str) -> String {
  let mut parts: Vec<&str> = Vec::new();
  if !base.is_empty() {
    parts.extend(
      base
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != "."),
    );
  }
  for segment in href.split('/') {
    match segment {
      "" | "." => {}
      ".." => {
        parts.pop();
      }
      other => parts.push(other),
    }
  }
  parts.join("/")
}

/// 解出 zip 内所有 txt/md 文本并按自然顺序拼接
fn read_zip_text(path: &Path) -> Result<String, String> {
  let file = fs::File::open(path).map_err(|error| error.to_string())?;
  let mut archive =
    zip::ZipArchive::new(file).map_err(|error| format!("无法解析压缩包：{error}"))?;

  let mut names: Vec<String> = Vec::new();
  for index in 0..archive.len() {
    if let Ok(entry) = archive.by_index(index) {
      if entry.is_dir() {
        continue;
      }
      let name = entry.name().to_string();
      if has_extension(Path::new(&name), &["txt", "md", "markdown"]) {
        names.push(name);
      }
    }
  }
  names.sort_by(|left, right| natural_compare(left, right));

  if names.is_empty() {
    return Err("压缩包里没有可阅读的文本文件（仅支持 txt / md）".to_string());
  }

  let mut text = String::new();
  for name in names {
    let Some(bytes) = zip_read_entry(&mut archive, &name) else {
      continue;
    };
    let body = decode_text_bytes(&bytes);
    let body = body.trim();
    if body.is_empty() {
      continue;
    }
    if !text.is_empty() {
      text.push_str("\n\n");
    }
    text.push_str(body);
  }

  if text.trim().is_empty() {
    return Err("压缩包里没有可阅读的文本内容".to_string());
  }
  Ok(text)
}

/// HTML 转纯文本：去掉 script/style 与标签，还原常见实体，块级标签断行
fn html_to_text(html: &str) -> String {
  const BLOCK_TAGS: &[&str] = &[
    "p", "div", "br", "h1", "h2", "h3", "h4", "h5", "h6", "li", "tr", "td", "section", "article",
    "blockquote", "pre", "hr",
  ];

  let mut raw = String::with_capacity(html.len() / 2);
  let mut chars = html.chars().peekable();
  let mut in_tag = false;
  let mut tag = String::new();
  let mut skip: Option<String> = None;

  while let Some(character) = chars.next() {
    if in_tag {
      if character == '>' {
        in_tag = false;
        let closing = tag.trim_start().starts_with('/');
        let name = tag
          .trim_start_matches('/')
          .trim()
          .chars()
          .take_while(|value| !value.is_whitespace() && *value != '/')
          .collect::<String>()
          .to_ascii_lowercase();

        if let Some(skipping) = &skip {
          if closing && *skipping == name {
            skip = None;
          }
        } else if !closing && (name == "script" || name == "style") {
          skip = Some(name);
        } else if BLOCK_TAGS.contains(&name.as_str()) && !raw.ends_with('\n') {
          raw.push('\n');
        }
        tag.clear();
      } else {
        tag.push(character);
      }
      continue;
    }

    if skip.is_some() {
      if character == '<' {
        in_tag = true;
        tag.clear();
      }
      continue;
    }

    match character {
      '<' => {
        in_tag = true;
        tag.clear();
      }
      '&' => {
        let mut entity = String::from("&");
        let mut guard = 0;
        while let Some(&next) = chars.peek() {
          if guard >= 10 || !(next.is_ascii_alphanumeric() || next == '#' || next == ';') {
            break;
          }
          entity.push(next);
          chars.next();
          guard += 1;
          if next == ';' {
            break;
          }
        }
        raw.push_str(&decode_entity(&entity));
      }
      _ => raw.push(character),
    }
  }

  raw
    .lines()
    .map(|line| line.trim())
    .filter(|line| !line.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

/// 还原 HTML 实体（常见具名 + 十进制/十六进制数字实体）
fn decode_entity(entity: &str) -> String {
  match entity {
    "&amp;" => "&".to_string(),
    "&lt;" => "<".to_string(),
    "&gt;" => ">".to_string(),
    "&quot;" => "\"".to_string(),
    "&apos;" => "'".to_string(),
    "&nbsp;" => " ".to_string(),
    _ => {
      if let Some(rest) = entity.strip_prefix("&#") {
        let body = rest.strip_suffix(';').unwrap_or(rest);
        let code = if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
          u32::from_str_radix(hex, 16).ok()
        } else {
          body.parse::<u32>().ok()
        };
        if let Some(value) = code.and_then(char::from_u32) {
          return value.to_string();
        }
      }
      entity.to_string()
    }
  }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkMetadataPatch {
  category: String,
  item_id: String,
  rating: Option<u8>,
  #[serde(default)]
  add_tags: Vec<String>,
  #[serde(default)]
  remove_tags: Vec<String>,
}

/// 批量整理：一次性写入多条的分级与标签（只加载/写盘一次，比逐条调用快得多）。
#[tauri::command]
fn bulk_update_metadata(
  app: AppHandle,
  resource_root: String,
  patches: Vec<BulkMetadataPatch>,
) -> Result<usize, String> {
  let root = PathBuf::from(&resource_root);
  let mut metadata = load_library_metadata(&app, &root)?;
  let mut changed = 0usize;

  for patch in patches {
    let key = format!("{}/{}", patch.category, patch.item_id);
    let entry = metadata.entry(key).or_default();

    if let Some(rating) = patch.rating {
      entry.rating = Some(rating.min(2));
      entry.adult = Some(rating >= 2);
    }

    if !patch.remove_tags.is_empty() {
      if let Some(tags) = entry.tags.as_mut() {
        tags.retain(|tag| !patch.remove_tags.iter().any(|remove| remove == tag));
      }
    }

    if !patch.add_tags.is_empty() {
      let mut tags = entry.tags.clone().unwrap_or_default();
      for tag in patch.add_tags {
        let trimmed = tag.trim().to_string();
        if !trimmed.is_empty() && !tags.iter().any(|existing| existing == &trimmed) {
          tags.push(trimmed);
        }
      }
      entry.tags = if tags.is_empty() { None } else { Some(tags) };
    }

    changed += 1;
  }

  write_library_metadata(&app, &root, &metadata)?;
  Ok(changed)
}

/// 给任意分类的条目设置封面（把图片写进该条目的 cover/ 目录）。
#[tauri::command]
fn set_item_cover(
  resource_root: String,
  category: String,
  item_id: String,
  image: CoverImageInput,
) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let cover_dir = root.join(&category).join(&item_id).join("cover");
  fs::create_dir_all(&cover_dir).map_err(|error| error.to_string())?;
  clear_cover_dir_images(&cover_dir)?;

  let bytes = decode_base64(&image.data)?;
  let file_name = format!("cover_{}_{}", now_timestamp(), sanitize_file_name(&image.name));
  let cover_path = cover_dir.join(file_name);
  fs::write(&cover_path, bytes).map_err(|error| error.to_string())?;
  Ok(path_to_string(cover_path))
}

/// 启动可执行文件（工作目录设为其所在目录，很多游戏依赖此），返回子进程句柄
fn launch_executable_spawn(path: &Path) -> Result<std::process::Child, String> {
  let working_dir = path.parent().unwrap_or_else(|| Path::new("."));
  std::process::Command::new(path)
    .current_dir(working_dir)
    .spawn()
    .map_err(|error| format!("启动失败：{}（{error}）", path.display()))
}

/// 判断是否为网页游戏（html 文件）
fn is_web_game(path: &Path) -> bool {
  path
    .extension()
    .and_then(|value| value.to_str())
    .map(|extension| {
      let lower = extension.to_ascii_lowercase();
      lower == "html" || lower == "htm"
    })
    .unwrap_or(false)
}

/// 用默认浏览器打开网页游戏
fn open_web_game(path: &Path) -> Result<(), String> {
  #[cfg(windows)]
  {
    std::process::Command::new("cmd")
      .arg("/C")
      .arg("start")
      .arg("")
      .arg(path)
      .spawn()
      .map_err(|error| format!("打开网页游戏失败：{error}"))?;
    Ok(())
  }
  #[cfg(not(windows))]
  {
    let _ = path;
    Err("当前平台不支持打开网页游戏".to_string())
  }
}

/// 尝试把游戏进程的主窗口嵌入到应用窗口（Windows SetParent）。
/// 失败返回 Err——此时游戏已在独立窗口运行，由调用方回退，不算启动失败。
#[cfg(windows)]
fn embed_game_window(app: &AppHandle, pid: u32) -> Result<(), String> {
  use winapi::shared::windef::{HWND, RECT};
  use winapi::um::winuser::{GetClientRect, GetWindowRect, SWP_SHOWWINDOW, SetParent, SetWindowPos};

  // 1. 应用主窗口句柄
  let main_hwnd = app
    .get_webview_window("main")
    .and_then(|window| window.hwnd().ok())
    .map(|hwnd| hwnd.0 as HWND)
    .ok_or_else(|| "获取应用窗口失败".to_string())?;

  // 2. 轮询等待游戏主窗口出现（最多 15 秒）
  let game_hwnd = wait_for_process_window(pid, main_hwnd, 15000)?;

  unsafe {
    // 3. 记录游戏窗口原始大小（SetParent 前仍是屏幕坐标）
    let mut game_rect: RECT = std::mem::zeroed();
    GetWindowRect(game_hwnd, &mut game_rect);
    let game_w = game_rect.right - game_rect.left;
    let game_h = game_rect.bottom - game_rect.top;

    // 4. 收养为子窗口（保留标题栏和边框，用户可拖动标题栏、拖边框调整大小）
    SetParent(game_hwnd, main_hwnd);

    // 5. 居中显示，保持原始大小（不拉伸、不裁切）
    let mut client: RECT = std::mem::zeroed();
    GetClientRect(main_hwnd, &mut client);
    let client_w = client.right - client.left;
    let client_h = client.bottom - client.top;
    let x = ((client_w - game_w) / 2).max(0);
    let y = ((client_h - game_h) / 2).max(0);
    SetWindowPos(game_hwnd, std::ptr::null_mut(), x, y, game_w, game_h, SWP_SHOWWINDOW);
  }

  Ok(())
}

#[cfg(windows)]
struct FindWindowContext {
  pid: u32,
  self_hwnd: winapi::shared::windef::HWND,
  best: winapi::shared::windef::HWND,
  best_area: i64,
}

#[cfg(windows)]
unsafe extern "system" fn enum_game_windows(
  hwnd: winapi::shared::windef::HWND,
  lparam: winapi::shared::minwindef::LPARAM,
) -> winapi::shared::minwindef::BOOL {
  use winapi::shared::windef::RECT;
  use winapi::um::winuser::{
    GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
  };

  let ctx = &mut *(lparam as *mut FindWindowContext);

  let mut window_pid: u32 = 0;
  GetWindowThreadProcessId(hwnd, &mut window_pid);
  if window_pid != ctx.pid || hwnd == ctx.self_hwnd {
    return 1;
  }
  if IsWindowVisible(hwnd) == 0 {
    return 1;
  }
  // 排除无标题的工具窗口（启动器/控制台等也可能有标题，交给面积筛选）
  if GetWindowTextLengthW(hwnd) == 0 {
    return 1;
  }

  let mut rect: RECT = std::mem::zeroed();
  if GetWindowRect(hwnd, &mut rect) == 0 {
    return 1;
  }
  let area = ((rect.right - rect.left) as i64) * ((rect.bottom - rect.top) as i64);
  if area > ctx.best_area {
    ctx.best_area = area;
    ctx.best = hwnd;
  }
  1
}

#[cfg(windows)]
fn find_process_main_window(
  pid: u32,
  self_hwnd: winapi::shared::windef::HWND,
) -> Option<winapi::shared::windef::HWND> {
  use winapi::um::winuser::EnumWindows;

  let mut ctx = FindWindowContext {
    pid,
    self_hwnd,
    best: std::ptr::null_mut(),
    best_area: 0,
  };

  unsafe {
    EnumWindows(
      Some(enum_game_windows),
      &mut ctx as *mut FindWindowContext as winapi::shared::minwindef::LPARAM,
    );
  }

  if ctx.best.is_null() {
    None
  } else {
    Some(ctx.best)
  }
}

#[cfg(windows)]
fn wait_for_process_window(
  pid: u32,
  self_hwnd: winapi::shared::windef::HWND,
  timeout_ms: u64,
) -> Result<winapi::shared::windef::HWND, String> {
  let start = std::time::Instant::now();
  loop {
    if let Some(hwnd) = find_process_main_window(pid, self_hwnd) {
      return Ok(hwnd);
    }
    if start.elapsed().as_millis() as u64 >= timeout_ms {
      return Err("等待游戏窗口超时".to_string());
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
  }
}

/// 清洗文件名：去掉路径分隔符等危险字符
fn sanitize_file_name(name: &str) -> String {
  let cleaned = name
    .chars()
    .map(|ch| {
      if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
        '_'
      } else {
        ch
      }
    })
    .collect::<String>();
  let trimmed = cleaned.trim();
  if trimmed.is_empty() {
    "image.png".to_string()
  } else {
    trimmed.to_string()
  }
}

/// 明显不是游戏启动器的 exe 名字提示（卸载器/升级器/运行库/崩溃处理器等）
const NON_GAME_EXE_HINTS: &[&str] = &[
  "uninstall",
  "unins",
  "update",
  "updater",
  "setup",
  "crash",
  "redist",
  "dxsetup",
  "webview",
  "installer",
  "remove",
  "repair",
];

/// 收集游戏 source 目录（含少量子目录）里的可执行文件，排除干扰项
fn collect_game_launchers(source_dir: &Path) -> Vec<PathBuf> {
  let mut exes = collect_matching_files(source_dir, &["exe"], 3);
  exes.retain(|path| {
    let name = path
      .file_name()
      .and_then(|value| value.to_str())
      .unwrap_or_default()
      .to_ascii_lowercase();
    !NON_GAME_EXE_HINTS.iter().any(|hint| name.contains(hint))
  });
  exes
}

/// 游戏启动信息：当前绑定的路径 + 自动探测的候选
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GameLaunchInfo {
  launch_path: Option<String>,
  candidates: Vec<String>,
  source_dir: String,
}

#[tauri::command]
fn get_game_launch(
  app: AppHandle,
  resource_root: String,
  group_id: String,
) -> Result<GameLaunchInfo, String> {
  let root = PathBuf::from(&resource_root);
  let group_dir = root.join("games").join(&group_id);
  if !group_dir.is_dir() {
    return Err(format!("游戏不存在：{group_id}"));
  }
  let metadata = load_library_metadata(&app, &root)?;
  let launch_path = metadata
    .get(&format!("games/{group_id}"))
    .and_then(|entry| entry.launch_path.clone());
  let source_dir = group_dir.join("source");
  let source_dir_path = path_to_string(source_dir.clone());
  let candidates = collect_game_launchers(&source_dir)
    .into_iter()
    .map(path_to_string)
    .collect();
  Ok(GameLaunchInfo {
    launch_path,
    candidates,
    source_dir: source_dir_path,
  })
}


/// 保存漫画某一页到截图库：复制到 library/screenshots/shot_N/source/，返回新 group id
#[tauri::command]
fn save_page_snapshot(
  app: AppHandle,
  resource_root: String,
  source_path: String,
  display_name: Option<String>,
) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let source = PathBuf::from(&source_path);
  if !source.is_file() {
    return Err(format!("文件不存在：{source_path}"));
  }

  let screenshots_dir = root.join("screenshots");
  let group_dir = next_sequential_group_dir(&screenshots_dir, "screenshots");
  let source_dir = group_dir.join("source");
  fs::create_dir_all(&source_dir).map_err(|error| error.to_string())?;

  let file_name = source
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or("page.png");
  fs::copy(&source, source_dir.join(file_name)).map_err(|error| error.to_string())?;

  let group_id = group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();

  // 标题：优先 display_name（如“漫画名 第X章 P3”），否则用文件名
  let title = display_name
    .as_deref()
    .map(str::trim)
    .filter(|name| !name.is_empty())
    .map(str::to_string)
    .unwrap_or_else(|| file_name.to_string());
  let mut metadata = load_library_metadata(&app, &root)?;
  metadata.insert(
    format!("screenshots/{group_id}"),
    LibraryMetadataEntry {
      title: Some(title),
      summary: None,
      adult: None,
      rating: None,
      tags: None,
      alt_name: None,
      launch_path: None,
    },
  );
  write_library_metadata(&app, &root, &metadata)?;

  Ok(group_id)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScreenCapturePayload {
  left: i32,
  top: i32,
  width: i32,
  height: i32,
  image_base64: String,
}

/// 即时系统截屏（GDI BitBlt，~50ms）：返回虚拟屏幕区域 + RGBA PNG base64。
/// 前端在保存瞬间调用——此时选区遮罩已临时隐藏，截到的画面干净。
#[tauri::command]
fn capture_screen_instant() -> Result<ScreenCapturePayload, String> {
  let (left, top, width, height, pixels) = capture_screen_pixels()?;
  let png = encode_png_rgba(width as u32, height as u32, &pixels)?;
  Ok(ScreenCapturePayload {
    left,
    top,
    width,
    height,
    image_base64: encode_base64(&png),
  })
}

/// GDI 抓取虚拟屏幕（含多显示器）像素，返回 (left, top, width, height, BGRA→RGBA)
fn capture_screen_pixels() -> Result<(i32, i32, i32, i32, Vec<u8>), String> {
  #[cfg(windows)]
  unsafe {
    use winapi::ctypes::c_void;
    use winapi::shared::windef::HGDIOBJ;
    use winapi::um::wingdi::{
      BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits,
      SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
    };
    use winapi::um::winuser::{
      GetDC, GetSystemMetrics, ReleaseDC, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
      SM_YVIRTUALSCREEN,
    };

    let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    if width <= 0 || height <= 0 {
      return Err("无法获取屏幕尺寸".to_string());
    }

    let screen_dc = GetDC(std::ptr::null_mut());
    if screen_dc.is_null() {
      return Err("获取屏幕设备上下文失败".to_string());
    }
    let mem_dc = CreateCompatibleDC(screen_dc);
    if mem_dc.is_null() {
      let _ = ReleaseDC(std::ptr::null_mut(), screen_dc);
      return Err("创建内存设备上下文失败".to_string());
    }
    let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
    if bitmap.is_null() {
      let _ = DeleteDC(mem_dc);
      let _ = ReleaseDC(std::ptr::null_mut(), screen_dc);
      return Err("创建位图失败".to_string());
    }
    let old_bitmap = SelectObject(mem_dc, bitmap as HGDIOBJ);
    BitBlt(mem_dc, 0, 0, width, height, screen_dc, left, top, SRCCOPY);

    let mut info: BITMAPINFO = std::mem::zeroed();
    info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = width;
    info.bmiHeader.biHeight = -height; // top-down
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = BI_RGB;

    let mut pixels = vec![0u8; (width * height * 4) as usize];
    let copied = GetDIBits(
      mem_dc,
      bitmap,
      0,
      height as u32,
      pixels.as_mut_ptr() as *mut c_void,
      &mut info,
      DIB_RGB_COLORS,
    );

    let _ = SelectObject(mem_dc, old_bitmap);
    let _ = DeleteObject(bitmap as HGDIOBJ);
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(std::ptr::null_mut(), screen_dc);

    if copied == 0 {
      return Err("读取屏幕像素失败".to_string());
    }
    // BGRA → RGBA，并强制 alpha=255（防止半透明窗口/遮罩残留导致截图发灰）
    for chunk in pixels.chunks_exact_mut(4) {
      chunk.swap(0, 2);
      chunk[3] = 255;
    }
    Ok((left, top, width, height, pixels))
  }

  #[cfg(not(windows))]
  {
    Err("当前平台不支持即时截屏".to_string())
  }
}

/// 手写 PNG 编码（8-bit RGBA）：签名 + IHDR + IDAT(zlib) + IEND，零图片库依赖
fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
  use std::io::Write;
  if width == 0 || height == 0 {
    return Err("截图尺寸无效".to_string());
  }
  let expected = width as usize * height as usize * 4;
  if rgba.len() < expected {
    return Err("截图像素数据不完整".to_string());
  }

  let mut output = Vec::with_capacity(expected / 2 + 1024);
  output.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

  // IHDR
  let mut ihdr = Vec::with_capacity(13);
  ihdr.extend_from_slice(&width.to_be_bytes());
  ihdr.extend_from_slice(&height.to_be_bytes());
  ihdr.push(8); // bit depth
  ihdr.push(6); // color type: RGBA
  ihdr.extend_from_slice(&[0, 0, 0]); // compression / filter / interlace
  push_png_chunk(&mut output, b"IHDR", &ihdr);

  // IDAT：每行前加 filter byte 0
  let mut raw = Vec::with_capacity(height as usize * (1 + width as usize * 4));
  for row in rgba.chunks_exact(width as usize * 4).take(height as usize) {
    raw.push(0);
    raw.extend_from_slice(row);
  }
  let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
  encoder
    .write_all(&raw)
    .map_err(|error| format!("压缩截图失败：{error}"))?;
  let compressed = encoder
    .finish()
    .map_err(|error| format!("压缩截图失败：{error}"))?;
  push_png_chunk(&mut output, b"IDAT", &compressed);

  push_png_chunk(&mut output, b"IEND", &[]);
  Ok(output)
}

fn push_png_chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
  output.extend_from_slice(&(data.len() as u32).to_be_bytes());
  output.extend_from_slice(kind);
  output.extend_from_slice(data);
  let mut crc_input = Vec::with_capacity(4 + data.len());
  crc_input.extend_from_slice(kind);
  crc_input.extend_from_slice(data);
  output.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
  let mut crc = 0xFFFF_FFFFu32;
  for &byte in data {
    crc ^= byte as u32;
    for _ in 0..8 {
      crc = if crc & 1 != 0 {
        (crc >> 1) ^ 0xEDB8_8320
      } else {
        crc >> 1
      };
    }
  }
  !crc
}

/// 保存选区裁剪后的截图（base64 PNG）到截图库，并删除临时截屏文件
#[tauri::command]
fn save_crop_screenshot(
  app: AppHandle,
  resource_root: String,
  temp_path: String,
  image_data: String,
  display_name: Option<String>,
) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let screenshots_dir = root.join("screenshots");
  let group_dir = next_sequential_group_dir(&screenshots_dir, "screenshots");
  let source_dir = group_dir.join("source");
  fs::create_dir_all(&source_dir).map_err(|error| error.to_string())?;

  let bytes = decode_base64(&image_data)?;
  let file_name = format!("crop_{}.png", now_timestamp());
  fs::write(source_dir.join(&file_name), bytes).map_err(|error| error.to_string())?;

  // 清理临时截屏（旧版 PowerShell 截屏遗留，防残留）
  let tmp = PathBuf::from(&temp_path);
  if !temp_path.is_empty() && tmp.exists() {
    let _ = fs::remove_file(&tmp);
  }

  let group_id = group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();

  let title = display_name
    .as_deref()
    .map(str::trim)
    .filter(|name| !name.is_empty())
    .map(str::to_string)
    .unwrap_or_else(|| file_name.clone());
  let mut metadata = load_library_metadata(&app, &root)?;
  metadata.insert(
    format!("screenshots/{group_id}"),
    LibraryMetadataEntry {
      title: Some(title),
      summary: None,
      adult: None,
      rating: None,
      tags: None,
      alt_name: None,
      launch_path: None,
    },
  );
  write_library_metadata(&app, &root, &metadata)?;

  Ok(group_id)
}

/// 取消截图时清理临时截屏文件（旧版 PowerShell 截屏遗留，前端不再调用，保留兼容）
#[tauri::command]
fn remove_temp_screenshot(temp_path: String) -> Result<(), String> {
  let tmp = PathBuf::from(&temp_path);
  if !temp_path.is_empty() && tmp.exists() {
    fs::remove_file(&tmp).map_err(|error| error.to_string())?;
  }
  Ok(())
}

fn now_timestamp() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|duration| duration.as_secs())
    .unwrap_or(0)
}

/// 阻止/恢复系统息屏与睡眠（自动播放看漫画时防止电脑待机）
#[tauri::command]
fn set_keep_awake(enabled: bool) -> Result<(), String> {
  #[cfg(windows)]
  unsafe {
    use winapi::um::winbase::SetThreadExecutionState;
    // winbase.h 常量（winapi crate 未导出，自行定义）
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    let flags = if enabled {
      ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
      ES_CONTINUOUS
    };
    SetThreadExecutionState(flags);
  }
  Ok(())
}

/// 极简 base64 解码（PNG 数据用，零依赖）
fn decode_base64(data: &str) -> Result<Vec<u8>, String> {
  const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let value_of = |byte: u8| -> Option<u32> {
    TABLE
      .iter()
      .position(|&candidate| candidate == byte)
      .map(|index| index as u32)
  };

  let mut output = Vec::with_capacity(data.len() * 3 / 4);
  let mut buffer = 0u32;
  let mut bits = 0u32;
  for &byte in data.as_bytes() {
    if byte == b'=' {
      break;
    }
    let Some(value) = value_of(byte) else {
      continue; // 忽略空白/换行
    };
    buffer = (buffer << 6) | value;
    bits += 6;
    if bits >= 8 {
      bits -= 8;
      output.push((buffer >> bits) as u8);
    }
  }
  if output.is_empty() {
    return Err("截图数据为空".to_string());
  }
  Ok(output)
}

/// 极简 base64 编码（零依赖）
fn encode_base64(data: &[u8]) -> String {
  const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let mut output = String::with_capacity(data.len().div_ceil(3) * 4);
  for chunk in data.chunks(3) {
    let b0 = chunk[0] as u32;
    let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
    let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
    let value = (b0 << 16) | (b1 << 8) | b2;
    output.push(TABLE[(value >> 18) as usize & 63] as char);
    output.push(TABLE[(value >> 12) as usize & 63] as char);
    output.push(if chunk.len() > 1 {
      TABLE[(value >> 6) as usize & 63] as char
    } else {
      '='
    });
    output.push(if chunk.len() > 2 {
      TABLE[value as usize & 63] as char
    } else {
      '='
    });
  }
  output
}

/// 按分类前缀+序号生成下一个分组文件夹：videos→video_N、images→img_N、games→game_N。
/// 解析现有文件夹名里的最大序号 +1，序号被占用（竞态）则继续递增。
fn next_sequential_group_dir(category_dir: &Path, category: &str) -> PathBuf {
  let prefix = match category {
    "videos" => "video",
    "images" => "img",
    "games" => "game",
    "comics" => "comic",
    "music" => "music",
    "live2d" => "live2d",
    "novels" => "novel",
    _ => "group",
  };

  // 收集已用序号，从 1 开始找第一个空洞——删除后留下的空位可被后续添加复用
  let mut used = Vec::new();
  if let Ok(entries) = fs::read_dir(category_dir) {
    for entry in entries.flatten() {
      let name = entry.file_name().to_string_lossy().to_string();
      let Some(number_str) = name.strip_prefix(prefix).and_then(|rest| rest.strip_prefix('_')) else {
        continue;
      };
      if let Ok(number) = number_str.parse::<usize>() {
        used.push(number);
      }
    }
  }

  let mut number = 1usize;
  while used.contains(&number) {
    number += 1;
  }
  category_dir.join(format!("{prefix}_{number}"))
}

/// 复制目录内容，但跳过以 . 开头的隐藏文件/目录
fn copy_visible_dir_contents(source: &Path, target: &Path) -> std::io::Result<()> {
  for entry in fs::read_dir(source)? {
    let entry = entry?;
    let name = entry.file_name();
    if name.to_string_lossy().starts_with('.') {
      continue;
    }
    let from = entry.path();
    let to = target.join(&name);
    if from.is_dir() {
      fs::create_dir_all(&to)?;
      copy_visible_dir_contents(&from, &to)?;
    } else {
      if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
      }
      fs::copy(&from, &to)?;
    }
  }
  Ok(())
}

fn copy_dir_contents(source: &Path, target: &Path) -> std::io::Result<()> {
  for entry in fs::read_dir(source)? {
    let entry = entry?;
    let from = entry.path();
    let to = target.join(entry.file_name());

    if from.is_dir() {
      fs::create_dir_all(&to)?;
      copy_dir_contents(&from, &to)?;
    } else {
      // 目标目录可能还不存在（例如文件夹里第一个就是文件），先补齐父目录
      if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
      }
      fs::copy(&from, &to)?;
    }
  }

  Ok(())
}

fn scan_category(
  root: &Path,
  category: &str,
  metadata: &HashMap<String, LibraryMetadataEntry>,
) -> Result<Vec<LibraryItemPayload>, String> {
  let category_dir = root.join(category);
  if !category_dir.is_dir() {
    return Ok(Vec::new());
  }

  let mut group_dirs = read_directories_sorted(&category_dir)?;
  group_dirs.sort_by(|left, right| {
    natural_compare_paths(left, right)
  });

  group_dirs
    .into_iter()
    .map(|group_dir| scan_group(root, category, &group_dir, metadata))
    .collect()
}

fn scan_group(
  root: &Path,
  category: &str,
  group_dir: &Path,
  metadata: &HashMap<String, LibraryMetadataEntry>,
) -> Result<LibraryItemPayload, String> {
  let source_dir = group_dir.join("source");
  let cover_dir = group_dir.join("cover");
  let source_entries = read_source_entries(root, &source_dir)?;
  let relative_path = to_relative_path(root, group_dir);
  let group_id = group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or(category)
    .to_string();
  let metadata_key = format!("{category}/{group_id}");
  let metadata_entry = metadata.get(&metadata_key).cloned().unwrap_or_default();

  let cover_path = find_cover_path(category, &cover_dir, &source_dir);
  let preview_path = find_preview_path(category, &source_dir, cover_path.clone());
  let preview_image_paths = find_preview_image_paths(category, &cover_dir, &source_dir, cover_path.as_ref());
  let cover_type = if category == "videos" && cover_path.is_none() && preview_path.is_some() {
    "video".to_string()
  } else if cover_path.is_some() {
    "image".to_string()
  } else {
    "fallback".to_string()
  };

  let source_count = count_primary_items(category, &source_dir)?;
  let summary = metadata_entry
    .summary
    .clone()
    .unwrap_or_else(|| summarize_group(category, source_count));
  let title = metadata_entry.title.clone().unwrap_or_else(|| group_id.clone());
  let alt_name = metadata_entry.alt_name.clone();
  let modified_at = read_modified_timestamp(group_dir);
  let rating = rating_of(&metadata_entry);
  let tags = tags_of(&metadata_entry);

  Ok(LibraryItemPayload {
    id: group_id,
    title,
    alt_name,
    category: category.to_string(),
    summary,
    relative_path,
    cover_type,
    cover_path: cover_path.map(path_to_string),
    // 缩略图在整库扫描完成后统一并发生成（见 attach_cover_thumbnails）
    cover_thumb_path: None,
    preview_path: preview_path.map(path_to_string),
    preview_image_paths: preview_image_paths.into_iter().map(path_to_string).collect(),
    source_count,
    modified_at,
    source_entries,
    rating,
    tags,
  })
}

pub(crate) fn load_library_metadata(app: &AppHandle, root: &Path) -> Result<HashMap<String, LibraryMetadataEntry>, String> {
  for metadata_file in metadata_file_candidates(app, root) {
    if !metadata_file.exists() {
      continue;
    }

    match fs::read_to_string(&metadata_file) {
      Ok(_) => return load_classified_metadata(&metadata_file),
      Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
      Err(error) => return Err(error.to_string()),
    }
  }

  Ok(HashMap::new())
}

fn load_classified_metadata(metadata_file:&Path)->Result<HashMap<String,LibraryMetadataEntry>,String>{
 static LOCK:std::sync::Mutex<()>=std::sync::Mutex::new(());let _guard=LOCK.lock().map_err(|_|"分级迁移锁不可用")?;
 let content=fs::read_to_string(metadata_file).map_err(|e|e.to_string())?;
 let mut metadata=serde_json::from_str::<HashMap<String,LibraryMetadataEntry>>(&content).map_err(|e|e.to_string())?;
 let marker=metadata_file.with_extension("adult-default-v1");
 if !marker.exists(){let backup=metadata_file.with_extension("before-adult-default.json");if !backup.exists(){fs::copy(metadata_file,backup).map_err(|e|e.to_string())?;}
 for entry in metadata.values_mut(){entry.rating=Some(2);entry.adult=Some(true);}
 write_metadata_file(metadata_file,&serde_json::to_string_pretty(&metadata).map_err(|e|e.to_string())?)?;
 fs::write(marker,b"adult-default-v1").map_err(|e|e.to_string())?;}
 Ok(metadata)
}

/// 新建条目时写入默认分级（由前端按当前显示范围传入：0 全年龄 / 1 R15 / 2 18+）。
/// 已有 metadata 的条目不会被覆盖，只补写分级字段。
fn write_initial_rating(
  app: &AppHandle,
  root: &Path,
  key: &str,
  rating: Option<u8>,
) -> Result<(), String> {
  let Some(value) = rating else {
    return Ok(());
  };

  let mut metadata = load_library_metadata(app, root)?;
  let entry = metadata.entry(key.to_string()).or_default();
  entry.rating = Some(value);
  entry.adult = Some(value >= 2);
  write_library_metadata(app, root, &metadata)
}

fn write_library_metadata(
  app: &AppHandle,
  root: &Path,
  metadata: &HashMap<String, LibraryMetadataEntry>,
) -> Result<(), String> {
  let content = serde_json::to_string_pretty(metadata).map_err(|error| error.to_string())?;

  let candidates = metadata_file_candidates(app, root);
  let mut errors = Vec::new();

  for metadata_file in candidates {
    match write_metadata_file(&metadata_file, &content) {
      Ok(()) => { fs::write(metadata_file.with_extension("adult-default-v1"),b"adult-default-v1").map_err(|e|e.to_string())?; return Ok(()); },
      Err(error) => errors.push(format!("{} => {}", metadata_file.display(), error)),
    }
  }

  if errors.is_empty() {
    Err("保存失败".to_string())
  } else {
    Err(format!("保存失败：{}", errors.join(" | ")))
  }
}

fn metadata_file_candidates(app: &AppHandle, root: &Path) -> Vec<PathBuf> {
  let mut paths = vec![metadata_file_path(root)];

  if let Some(appdata) = env::var_os("APPDATA") {
    paths.push(PathBuf::from(appdata).join("com.zerocat.catlibrary").join("library-metadata.json"));
  }

  if let Ok(app_data_dir) = app.path().app_data_dir() {
    paths.push(app_data_dir.join("library-metadata.json"));
  }

  paths.dedup();
  paths
}

fn write_metadata_file(path: &Path, content: &str) -> Result<(), String> {
  if let Some(parent) = path.parent() {
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
  }

  let temp=path.with_extension(format!("tmp-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e|e.to_string())?.as_nanos()));
  fs::write(&temp,content).map_err(|e|e.to_string())?;
  if let Err(e)=fs::rename(&temp,path){let _=fs::remove_file(&temp);return Err(e.to_string());}Ok(())
}

fn metadata_file_path(root: &Path) -> PathBuf {
  root
    .parent()
    .unwrap_or(root)
    .join("data")
    .join("metadata.json")
}

/// 报道根目录：素材库下的 reports/，一篇报道一个文件夹（自带素材，等于一个小仓库）
fn reports_root(root: &Path) -> PathBuf {
  root.join("reports")
}

fn report_dir(root: &Path, report_id: &str) -> PathBuf {
  reports_root(root).join(sanitize_file_name(report_id))
}

/// 旧版把全部报道塞在一个 data/reports.json 里，这里一次性迁移到「一篇一目录」
fn migrate_legacy_reports(root: &Path) {
  let legacy = root
    .parent()
    .unwrap_or(root)
    .join("data")
    .join("reports.json");
  if !legacy.is_file() {
    return;
  }

  let Ok(content) = fs::read_to_string(&legacy) else {
    return;
  };
  let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(&content) else {
    return;
  };

  for report in &list {
    let Some(id) = report.get("id").and_then(|value| value.as_str()) else {
      continue;
    };
    let dir = report_dir(root, id);
    if fs::create_dir_all(&dir).is_err() {
      continue;
    }
    if let Ok(text) = serde_json::to_string_pretty(report) {
      let _ = fs::write(dir.join("report.json"), text);
    }
  }

  let _ = fs::rename(&legacy, legacy.with_extension("json.migrated"));
}

fn report_asset_kind(path: &Path) -> &'static str {
  const IMAGE: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp"];
  const VIDEO: &[&str] = &["mp4", "mkv", "avi", "mov", "webm", "wmv", "m4v", "ts", "m2ts"];
  const AUDIO: &[&str] = &["mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "wma"];
  const TEXT: &[&str] = &["txt", "md", "markdown", "json"];

  if has_extension(path, IMAGE) {
    "image"
  } else if has_extension(path, VIDEO) {
    "video"
  } else if has_extension(path, AUDIO) {
    "audio"
  } else if has_extension(path, TEXT) {
    "text"
  } else {
    "other"
  }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportAssetPayload {
  name: String,
  relative_path: String,
  path: String,
  kind: String,
  size: u64,
}

fn collect_report_assets(
  base_dir: &Path,
  current_dir: &Path,
  out: &mut Vec<ReportAssetPayload>,
) -> Result<(), String> {
  if !current_dir.is_dir() {
    return Ok(());
  }

  let mut entries = fs::read_dir(current_dir)
    .map_err(|error| error.to_string())?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.path())
    .collect::<Vec<_>>();
  entries.sort_by(|left, right| natural_compare_paths(left, right));

  for entry in entries {
    if entry.is_dir() {
      collect_report_assets(base_dir, &entry, out)?;
      continue;
    }
    if !entry.is_file() {
      continue;
    }

    let relative = entry
      .strip_prefix(base_dir)
      .unwrap_or(&entry)
      .to_string_lossy()
      .replace('\\', "/");
    let size = fs::metadata(&entry).map(|meta| meta.len()).unwrap_or(0);
    let name = entry
      .file_name()
      .map(|name| name.to_string_lossy().to_string())
      .unwrap_or_default();
    let kind = report_asset_kind(&entry).to_string();
    let absolute = path_to_string(entry);

    out.push(ReportAssetPayload {
      name,
      relative_path: relative,
      path: absolute,
      kind,
      size,
    });
  }

  Ok(())
}

/// 读取全部报道：扫描 reports/<id>/report.json（顺带迁移旧格式）
#[tauri::command]
fn list_reports(resource_root: String) -> Result<Vec<serde_json::Value>, String> {
  let root = PathBuf::from(&resource_root);
  migrate_legacy_reports(&root);

  let base = reports_root(&root);
  if !base.is_dir() {
    return Ok(Vec::new());
  }

  let mut reports = Vec::new();
  for entry in fs::read_dir(&base).map_err(|error| error.to_string())? {
    let Ok(entry) = entry else {
      continue;
    };
    let path = entry.path().join("report.json");
    if !path.is_file() {
      continue;
    }
    if let Ok(content) = fs::read_to_string(&path) {
      if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
        reports.push(value);
      }
    }
  }

  Ok(reports)
}

/// 保存单篇报道（reports/<id>/report.json，先写临时文件再替换）
#[tauri::command]
fn save_report(resource_root: String, report: serde_json::Value) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let id = report
    .get("id")
    .and_then(|value| value.as_str())
    .ok_or_else(|| "报道缺少 id".to_string())?;

  let dir = report_dir(&root, id);
  fs::create_dir_all(&dir).map_err(|error| error.to_string())?;

  let content = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
  let path = dir.join("report.json");
  let temp = dir.join("report.json.tmp");
  fs::write(&temp, content).map_err(|error| error.to_string())?;
  fs::rename(&temp, &path).map_err(|error| error.to_string())?;

  Ok(())
}

/// 删除整篇报道（连同它自带的素材目录）
#[tauri::command]
fn delete_report(resource_root: String, report_id: String) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let dir = report_dir(&root, &report_id);
  if dir.is_dir() {
    fs::remove_dir_all(&dir).map_err(|error| error.to_string())?;
  }
  Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportImportPayload {
  /// 导入后在库里的根目录（绝对路径）
  root: String,
  /// 这一批导入的文件
  assets: Vec<ReportAssetPayload>,
}

/// 把一个本地文件夹整体导入某篇报道的 source/ 里
#[tauri::command]
fn import_report_folder(
  resource_root: String,
  report_id: String,
  folder_path: String,
) -> Result<ReportImportPayload, String> {
  let root = PathBuf::from(&resource_root);
  let source = PathBuf::from(&folder_path);
  if !source.is_dir() {
    return Err("请选择一个文件夹".to_string());
  }

  let folder_name = source
    .file_name()
    .map(|name| name.to_string_lossy().to_string())
    .filter(|name| !name.is_empty())
    .unwrap_or_else(|| "素材".to_string());

  let source_root = report_dir(&root, &report_id).join("source");
  fs::create_dir_all(&source_root).map_err(|error| error.to_string())?;

  // 同名目录已存在时加后缀，避免覆盖已有素材
  let mut target = source_root.join(&folder_name);
  let mut index = 2;
  while target.exists() {
    target = source_root.join(format!("{folder_name}({index})"));
    index += 1;
  }

  fs::create_dir_all(&target).map_err(|error| error.to_string())?;
  copy_dir_contents(&source, &target).map_err(|error| error.to_string())?;

  let mut assets = Vec::new();
  collect_report_assets(&target, &target, &mut assets)?;

  Ok(ReportImportPayload {
    root: path_to_string(target),
    assets,
  })
}

/// 列出某篇报道自带素材目录里的全部文件
#[tauri::command]
fn list_report_assets(
  resource_root: String,
  report_id: String,
) -> Result<Vec<ReportAssetPayload>, String> {
  let root = PathBuf::from(&resource_root);
  let source_root = report_dir(&root, &report_id).join("source");
  let mut assets = Vec::new();
  collect_report_assets(&source_root, &source_root, &mut assets)?;
  Ok(assets)
}

fn normalize_metadata_value(value: String) -> Option<String> {
  let trimmed = value.trim();
  if trimmed.is_empty() {
    None
  } else {
    Some(trimmed.to_string())
  }
}

fn read_directories_sorted(path: &Path) -> Result<Vec<PathBuf>, String> {
  let mut entries = fs::read_dir(path)
    .map_err(|error| error.to_string())?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.path())
    .filter(|path| path.is_dir())
    .collect::<Vec<_>>();

  entries.sort();
  Ok(entries)
}

fn natural_compare_paths(left: &Path, right: &Path) -> std::cmp::Ordering {
  let left_name = left.file_name().and_then(|value| value.to_str()).unwrap_or_default();
  let right_name = right.file_name().and_then(|value| value.to_str()).unwrap_or_default();
  natural_compare(left_name, right_name)
}

fn natural_compare(left: &str, right: &str) -> std::cmp::Ordering {
  let left_chars = left.chars().collect::<Vec<_>>();
  let right_chars = right.chars().collect::<Vec<_>>();
  let mut left_index = 0;
  let mut right_index = 0;

  while left_index < left_chars.len() && right_index < right_chars.len() {
    let left_char = left_chars[left_index];
    let right_char = right_chars[right_index];

    if left_char.is_ascii_digit() && right_char.is_ascii_digit() {
      let left_start = left_index;
      let right_start = right_index;

      while left_index < left_chars.len() && left_chars[left_index].is_ascii_digit() {
        left_index += 1;
      }

      while right_index < right_chars.len() && right_chars[right_index].is_ascii_digit() {
        right_index += 1;
      }

      let left_number = left_chars[left_start..left_index]
        .iter()
        .collect::<String>()
        .parse::<u64>()
        .unwrap_or(0);
      let right_number = right_chars[right_start..right_index]
        .iter()
        .collect::<String>()
        .parse::<u64>()
        .unwrap_or(0);

      match left_number.cmp(&right_number) {
        std::cmp::Ordering::Equal => continue,
        other => return other,
      }
    }

    match left_char.to_ascii_lowercase().cmp(&right_char.to_ascii_lowercase()) {
      std::cmp::Ordering::Equal => {
        left_index += 1;
        right_index += 1;
      }
      other => return other,
    }
  }

  left_chars.len().cmp(&right_chars.len())
}

fn read_source_entries(root: &Path, source_dir: &Path) -> Result<Vec<LibrarySourceEntry>, String> {
  if !source_dir.is_dir() {
    return Ok(Vec::new());
  }

  let mut entries = fs::read_dir(source_dir)
    .map_err(|error| error.to_string())?
    .filter_map(|entry| entry.ok())
    .collect::<Vec<_>>();

  entries.sort_by(|left, right| natural_compare_paths(&left.path(), &right.path()));

  Ok(entries
    .into_iter()
    .map(|entry| LibrarySourceEntry {
      name: entry.file_name().to_string_lossy().to_string(),
      path: path_to_string(entry.path()),
      relative_path: to_relative_path(root, &entry.path()),
      is_directory: entry.path().is_dir(),
    })
    .collect())
}

fn collect_music_tracks(
  source_dir: &Path,
  current_dir: &Path,
  out: &mut Vec<MusicTrackPayload>,
) -> Result<(), String> {
  if !current_dir.is_dir() {
    return Ok(());
  }

  let mut entries = fs::read_dir(current_dir)
    .map_err(|error| error.to_string())?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.path())
    .collect::<Vec<_>>();
  entries.sort_by(|left, right| natural_compare_paths(left, right));

  for entry in entries {
    if entry.is_dir() {
      collect_music_tracks(source_dir, &entry, out)?;
      continue;
    }

    if !entry.is_file() || !has_extension(&entry, AUDIO_EXTENSIONS) {
      continue;
    }

    let relative = entry
      .strip_prefix(source_dir)
      .unwrap_or(&entry)
      .to_string_lossy()
      .replace('\\', "/");
    let extension = entry
      .extension()
      .and_then(|value| value.to_str())
      .unwrap_or("")
      .to_ascii_uppercase();
    let bucket = music_bucket_from_relative_path(&relative, &extension);
    let name = entry
      .file_stem()
      .and_then(|value| value.to_str())
      .unwrap_or_else(|| {
        entry
          .file_name()
          .and_then(|value| value.to_str())
          .unwrap_or("unknown")
      })
      .to_string();

    out.push(MusicTrackPayload {
      name,
      path: path_to_string(entry),
      relative_path: relative,
      bucket,
      format: extension,
    });
  }

  Ok(())
}

fn music_bucket_from_relative_path(relative_path: &str, extension: &str) -> String {
  let normalized = relative_path.replace('\\', "/");
  let mut parts = normalized.split('/').filter(|part| !part.is_empty());
  let top_level = parts.next();
  let has_nested = parts.next().is_some();

  match (top_level, has_nested) {
    (Some(first), true) => normalize_music_bucket_label(first),
    _ => {
      if extension.is_empty() {
        "根目录".to_string()
      } else {
        extension.to_string()
      }
    }
  }
}

fn normalize_music_bucket_label(raw: &str) -> String {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return "根目录".to_string();
  }

  if trimmed
    .chars()
    .all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '-')
  {
    return trimmed.replace('_', " ").replace('-', " ").to_ascii_uppercase();
  }

  trimmed.to_string()
}

fn clear_cover_dir_images(cover_dir: &Path) -> Result<(), String> {
  let images = collect_matching_files(cover_dir, IMAGE_EXTENSIONS, 3);
  for image in images {
    if image.is_file() {
      fs::remove_file(&image).map_err(|error| error.to_string())?;
    }
  }
  Ok(())
}

fn count_primary_items(category: &str, source_dir: &Path) -> Result<usize, String> {
  if !source_dir.is_dir() {
    return Ok(0);
  }

  // 漫画：统计章节数（source 下的子目录 = 章），而不是图片数
  if category == "comics" {
    let count = fs::read_dir(source_dir)
      .map_err(|error| error.to_string())?
      .filter_map(|entry| entry.ok())
      .map(|entry| entry.path())
      .filter(|path| path.is_dir())
      .count();
    return Ok(count);
  }

  // live2d：统计 psd 画稿数 + 模型数
  if category == "live2d" {
    let mut psd_files = Vec::new();
    let mut model_files = Vec::new();
    collect_psd_files(&source_dir.join("psd"), &mut psd_files)?;
    collect_model3_files(&source_dir.join("model"), &mut model_files)?;
    return Ok(psd_files.len() + model_files.len());
  }

  let extensions = match category {
    "images" => IMAGE_EXTENSIONS,
    "videos" => VIDEO_EXTENSIONS,
    "games" => GAME_FILE_EXTENSIONS,
    "screenshots" => IMAGE_EXTENSIONS,
    "music" => AUDIO_EXTENSIONS,
    "novels" => NOVEL_EXTENSIONS,
    _ => &[],
  };

  if category == "music" {
    return Ok(collect_matching_files(source_dir, AUDIO_EXTENSIONS, 8).len());
  }

  // 小说：章节可能放在子目录里，递归统计文本文件
  if category == "novels" {
    return Ok(collect_matching_files(source_dir, NOVEL_EXTENSIONS, 8).len());
  }

  let count = fs::read_dir(source_dir)
    .map_err(|error| error.to_string())?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.path())
    .filter(|path| {
      if category == "games" {
        path.is_dir() || has_extension(path, extensions)
      } else {
        path.is_file() && has_extension(path, extensions)
      }
    })
    .count();

  Ok(count)
}

fn summarize_group(category: &str, source_count: usize) -> String {
  match category {
    "images" => format!("{source_count} 张图片"),
    "videos" => format!("{source_count} 个视频"),
    "games" => format!("{source_count} 个条目"),
    "comics" => format!("{source_count} 章"),
    "screenshots" => format!("{source_count} 张截图"),
    "music" => format!("{source_count} 首曲目"),
    "live2d" => format!("{source_count} 项素材"),
    "novels" => format!("{source_count} 章"),
    _ => format!("{source_count} 项内容"),
  }
}

fn find_cover_path(category: &str, cover_dir: &Path, source_dir: &Path) -> Option<PathBuf> {
  find_first_matching_file(cover_dir, IMAGE_EXTENSIONS, 2).or_else(|| match category {
    "images" | "screenshots" => find_first_matching_file(source_dir, IMAGE_EXTENSIONS, 2),
    "games" => find_game_cover_in_source(source_dir),
    // 漫画：第一章的第一张图作为封面
    "comics" => find_first_comic_chapter_cover(source_dir),
    _ => None,
  })
}

/// 漫画封面：取第一章（自然排序第一个章节目录）里的第一张图片
fn find_first_comic_chapter_cover(source_dir: &Path) -> Option<PathBuf> {
  let mut chapters = read_directories_sorted(source_dir).ok()?;
  chapters.sort_by(|left, right| natural_compare_paths(left, right));
  for chapter in chapters {
    if let Some(image) = find_first_matching_file(&chapter, IMAGE_EXTENSIONS, 4) {
      return Some(image);
    }
  }
  None
}

fn find_preview_path(category: &str, source_dir: &Path, cover_path: Option<PathBuf>) -> Option<PathBuf> {
  match category {
    "videos" => find_first_matching_file(source_dir, VIDEO_EXTENSIONS, 2).or(cover_path),
    _ => cover_path,
  }
}

fn find_preview_image_paths(
  category: &str,
  cover_dir: &Path,
  source_dir: &Path,
  cover_path: Option<&PathBuf>,
) -> Vec<PathBuf> {
  // 漫画：每一章的第一张图作为轮播预览帧
  if category == "comics" {
    let mut chapters = read_directories_sorted(source_dir).ok().unwrap_or_default();
    chapters.sort_by(|left, right| natural_compare_paths(left, right));
    let mut images = Vec::new();
    for chapter in chapters {
      if let Some(image) = find_first_matching_file(&chapter, IMAGE_EXTENSIONS, 4) {
        images.push(image);
      }
    }
    if let Some(cover) = cover_path {
      images.retain(|path| path != cover);
      images.insert(0, cover.clone());
    }
    return images;
  }

  // 游戏：轮播 cover 目录里的所有图片（用户自选封面/预览）
  if category == "games" {
    return collect_matching_files(cover_dir, IMAGE_EXTENSIONS, 3);
  }

  if category != "images" && category != "screenshots" {
    return Vec::new();
  }

  let mut images = collect_matching_files(source_dir, IMAGE_EXTENSIONS, 2);
  if let Some(cover) = cover_path {
    images.retain(|path| path != cover);
    images.insert(0, cover.clone());
  }
  images
}

fn find_game_cover_in_source(source_dir: &Path) -> Option<PathBuf> {
  find_preferred_named_image(source_dir, 4).or_else(|| find_first_matching_file(source_dir, IMAGE_EXTENSIONS, 3))
}

fn find_preferred_named_image(path: &Path, max_depth: usize) -> Option<PathBuf> {
  if !path.is_dir() {
    return None;
  }

  let mut entries = fs::read_dir(path)
    .ok()?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.path())
    .collect::<Vec<_>>();
  entries.sort();

  for entry in &entries {
    if entry.is_file()
      && has_extension(entry, IMAGE_EXTENSIONS)
      && entry
        .file_stem()
        .and_then(|value| value.to_str())
        .map(|name| {
          let lowercase = name.to_ascii_lowercase();
          PREFERRED_GAME_IMAGE_NAMES
            .iter()
            .any(|preferred| lowercase.contains(preferred))
        })
        .unwrap_or(false)
    {
      return Some(entry.clone());
    }
  }

  if max_depth == 0 {
    return None;
  }

  for entry in entries {
    if entry.is_dir() {
      if let Some(found) = find_preferred_named_image(&entry, max_depth.saturating_sub(1)) {
        return Some(found);
      }
    }
  }

  None
}

fn find_first_matching_file(path: &Path, extensions: &[&str], max_depth: usize) -> Option<PathBuf> {
  if !path.is_dir() {
    return None;
  }

  let mut entries = fs::read_dir(path)
    .ok()?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.path())
    .collect::<Vec<_>>();
  entries.sort();

  for entry in &entries {
    if entry.is_file() && has_extension(entry, extensions) {
      return Some(entry.clone());
    }
  }

  if max_depth == 0 {
    return None;
  }

  for entry in entries {
    if entry.is_dir() {
      if let Some(found) = find_first_matching_file(&entry, extensions, max_depth.saturating_sub(1)) {
        return Some(found);
      }
    }
  }

  None
}

fn collect_matching_files(path: &Path, extensions: &[&str], max_depth: usize) -> Vec<PathBuf> {
  if !path.is_dir() {
    return Vec::new();
  }

  let mut entries = fs::read_dir(path)
    .ok()
    .into_iter()
    .flat_map(|iter| iter.filter_map(|entry| entry.ok()))
    .map(|entry| entry.path())
    .collect::<Vec<_>>();
  entries.sort_by(|left, right| natural_compare_paths(left, right));

  let mut results = Vec::new();

  for entry in &entries {
    if entry.is_file() && has_extension(entry, extensions) {
      results.push(entry.clone());
    }
  }

  if max_depth == 0 {
    return results;
  }

  for entry in entries {
    if entry.is_dir() {
      results.extend(collect_matching_files(&entry, extensions, max_depth.saturating_sub(1)));
    }
  }

  results
}

fn read_modified_timestamp(path: &Path) -> u64 {
  fs::metadata(path)
    .ok()
    .and_then(|metadata| metadata.modified().ok())
    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
    .map(|duration| duration.as_secs())
    .unwrap_or(0)
}

pub(crate) fn has_extension(path: &Path, extensions: &[&str]) -> bool {
  path
    .extension()
    .and_then(|value| value.to_str())
    .map(|extension| {
      let lowercase = extension.to_ascii_lowercase();
      extensions.iter().any(|candidate| lowercase == *candidate)
    })
    .unwrap_or(false)
}

fn to_relative_path(root: &Path, path: &Path) -> String {
  path
    .strip_prefix(root)
    .unwrap_or(path)
    .to_string_lossy()
    .replace('\\', "/")
}

fn path_to_string(path: PathBuf) -> String {
  path.to_string_lossy().to_string()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Live2dSources {
  model3: Vec<String>,
  psd: Vec<String>,
  /// 分层 PNG 骨架（非 Cubism）：source/rig/manifest.json 存在时给出其路径
  rig: Vec<String>,
}

/// 扫描 live2d 分组的 psd/ 与 model/ 两个槽，找出可预览的 psd 与 model3.json 路径。
#[tauri::command]
fn list_live2d_sources(resource_root: String, item_id: String) -> Result<Live2dSources, String> {
  let root = PathBuf::from(resource_root);
  let source_dir = root.join("live2d").join(&item_id).join("source");
  let mut model3 = Vec::new();
  let mut psd = Vec::new();
  collect_psd_files(&source_dir.join("psd"), &mut psd)?;
  collect_model3_files(&source_dir.join("model"), &mut model3)?;
  model3.sort();
  psd.sort();

  let mut rig = Vec::new();
  let rig_manifest = source_dir.join("rig").join("manifest.json");
  if rig_manifest.is_file() {
    rig.push(path_to_string(rig_manifest));
  }

  Ok(Live2dSources { model3, psd, rig })
}

/// 新建 live2d 角色：创建 live2d_N/source/psd 与 source/model 两个空槽。
#[tauri::command]
fn create_live2d_group(app: AppHandle, resource_root: String, rating: Option<u8>) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let live2d_dir = root.join("live2d");
  fs::create_dir_all(&live2d_dir).map_err(|error| error.to_string())?;
  let group_dir = next_sequential_group_dir(&live2d_dir, "live2d");
  fs::create_dir_all(group_dir.join("source").join("psd")).map_err(|error| error.to_string())?;
  fs::create_dir_all(group_dir.join("source").join("model")).map_err(|error| error.to_string())?;
  let group_id = group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();
  write_initial_rating(&app, &root, &format!("live2d/{group_id}"), rating)?;
  Ok(group_id)
}

/// 添加 psd 画稿到 live2d 角色的 psd 槽。
#[tauri::command]
fn add_live2d_psd(
  resource_root: String,
  group_id: String,
  psd_paths: Vec<String>,
) -> Result<Vec<String>, String> {
  let root = PathBuf::from(&resource_root);
  let psd_dir = root.join("live2d").join(&group_id).join("source").join("psd");
  fs::create_dir_all(&psd_dir).map_err(|error| error.to_string())?;
  let mut added = Vec::new();
  for path_str in &psd_paths {
    let src = PathBuf::from(path_str);
    if !src.is_file() {
      continue;
    }
    let file_name = match src.file_name() {
      Some(name) => name,
      None => continue,
    };
    let target = psd_dir.join(file_name);
    fs::copy(&src, &target).map_err(|error| error.to_string())?;
    added.push(path_to_string(target));
  }
  Ok(added)
}

/// 添加模型：把模型目录（或 model3.json 所在目录）内容复制到 model 槽。
#[tauri::command]
fn add_live2d_model(resource_root: String, group_id: String, model_path: String) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let model_dir = root.join("live2d").join(&group_id).join("source").join("model");
  fs::create_dir_all(&model_dir).map_err(|error| error.to_string())?;
  let src = PathBuf::from(&model_path);
  let src_dir = if src.is_dir() {
    src
  } else {
    match src.parent() {
      Some(parent) => parent.to_path_buf(),
      None => return Err("无法确定模型目录".to_string()),
    }
  };
  copy_dir_contents(&src_dir, &model_dir).map_err(|error| error.to_string())?;
  Ok(())
}

/// 删除 live2d 角色 psd 槽里的一个画稿文件。
#[tauri::command]
fn remove_live2d_psd(
  resource_root: String,
  group_id: String,
  psd_path: String,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let psd_dir = root.join("live2d").join(&group_id).join("source").join("psd");
  let target = PathBuf::from(&psd_path);
  if !target.starts_with(&psd_dir) {
    return Err("目标文件不在该角色的 PSD 槽内，已取消删除".to_string());
  }
  if target.is_file() {
    fs::remove_file(&target).map_err(|error| error.to_string())?;
  }
  Ok(())
}

/// 删除 live2d 角色的整个模型槽（runtime 模型目录）。
#[tauri::command]
fn remove_live2d_model(resource_root: String, group_id: String) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let model_dir = root.join("live2d").join(&group_id).join("source").join("model");
  if model_dir.is_dir() {
    fs::remove_dir_all(&model_dir).map_err(|error| error.to_string())?;
  }
  Ok(())
}

/// 保存 Live2D 角色封面（前端合成好的 PNG 字节）。
#[tauri::command]
fn save_live2d_cover(
  resource_root: String,
  group_id: String,
  png_data: Vec<u8>,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let cover_dir = root.join("live2d").join(&group_id).join("cover");
  fs::create_dir_all(&cover_dir).map_err(|error| error.to_string())?;
  let cover_path = cover_dir.join("cover.png");
  fs::write(&cover_path, png_data).map_err(|error| error.to_string())?;
  Ok(())
}

/// 把背景图 PNG 字节保存为图片分类的一个新分组（备份应用背景）。
#[tauri::command]
fn add_wallpaper_to_images(app: AppHandle, resource_root: String, png_data: Vec<u8>, rating: Option<u8>) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let images_dir = root.join("images");
  fs::create_dir_all(&images_dir).map_err(|error| error.to_string())?;
  let group_dir = next_sequential_group_dir(&images_dir, "images");
  let source_dir = group_dir.join("source");
  fs::create_dir_all(&source_dir).map_err(|error| error.to_string())?;
  fs::write(source_dir.join("wallpaper.png"), png_data).map_err(|error| error.to_string())?;
  let group_id = group_dir
    .file_name()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();
  write_initial_rating(&app, &root, &format!("images/{group_id}"), rating)?;
  Ok(group_id)
}

fn collect_psd_files(dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
  if !dir.is_dir() {
    return Ok(());
  }
  let entries = fs::read_dir(dir).map_err(|error| error.to_string())?;
  for entry in entries.flatten() {
    let path = entry.path();
    if path.is_dir() {
      collect_psd_files(&path, out)?;
      continue;
    }
    let is_psd = path
      .extension()
      .and_then(|value| value.to_str())
      .map(|extension| extension.eq_ignore_ascii_case("psd"))
      .unwrap_or(false);
    if is_psd {
      out.push(path_to_string(path));
    }
  }
  Ok(())
}

fn collect_model3_files(dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
  if !dir.is_dir() {
    return Ok(());
  }
  let entries = fs::read_dir(dir).map_err(|error| error.to_string())?;
  for entry in entries.flatten() {
    let path = entry.path();
    if path.is_dir() {
      collect_model3_files(&path, out)?;
      continue;
    }
    let name = path
      .file_name()
      .and_then(|value| value.to_str())
      .unwrap_or("")
      .to_ascii_lowercase();
    if name.ends_with(".model3.json") {
      out.push(path_to_string(path));
    }
  }
  Ok(())
}

/// 弹一个原生错误框。
/// 桌面端双击启动时没有控制台，窗口又可能根本没建出来，这是唯一还能让用户看到原因的办法。
#[cfg(windows)]
fn show_error_dialog(title: &str, message: &str) {
  use std::ffi::OsStr;
  use std::iter::once;
  use std::os::windows::ffi::OsStrExt;
  use winapi::um::winuser::{MessageBoxW, MB_ICONERROR, MB_OK};

  let wide = |text: &str| -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(once(0)).collect()
  };

  let title_wide = wide(title);
  let message_wide = wide(message);

  unsafe {
    MessageBoxW(
      std::ptr::null_mut(),
      message_wide.as_ptr(),
      title_wide.as_ptr(),
      MB_OK | MB_ICONERROR,
    );
  }
}

#[cfg(not(windows))]
fn show_error_dialog(title: &str, message: &str) {
  eprintln!("{title}: {message}");
}

/// 单实例保护：用命名互斥体判断是否已有实例在跑。
///
/// 不加这个的话，重复启动会去抢 WebView2 的用户数据目录，拿不到就报
/// `ERROR_BUSY（请求的资源在使用中）`，而且失败的那个实例不会退出，
/// 会一直占着目录，导致之后每次启动都打不开。
#[cfg(windows)]
fn other_instance_running() -> bool {
  use std::ffi::OsStr;
  use std::iter::once;
  use std::os::windows::ffi::OsStrExt;
  use winapi::um::errhandlingapi::GetLastError;
  use winapi::um::synchapi::CreateMutexW;

  /// ERROR_ALREADY_EXISTS：CreateMutexW 发现同名互斥体已存在时设置的错误码
  const ERROR_ALREADY_EXISTS: u32 = 183;

  let name: Vec<u16> = OsStr::new("Local\\com.zerocat.catlibrary.instance")
    .encode_wide()
    .chain(once(0))
    .collect();

  unsafe {
    // 句柄故意不释放：它要在整个进程生命周期内保持存在
    let handle = CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr());
    if handle.is_null() {
      return false;
    }
    GetLastError() == ERROR_ALREADY_EXISTS
  }
}

#[cfg(not(windows))]
fn other_instance_running() -> bool {
  false
}

/// 启动环境诊断。
///
/// WebView2 必须能启动它自己的子进程（msedgewebview2.exe）。
/// 如果本进程被放进带限制的 Job 对象，或者安全策略禁止创建子进程，
/// WebView2 会以 `ERROR_BUSY` 失败——所以先把这两件事记进日志。
#[cfg(windows)]
fn log_process_environment() {
  use std::os::windows::process::CommandExt;
  // CREATE_NO_WINDOW：GUI 进程 spawn 控制台程序（cmd.exe）时，避免弹出控制台窗口。
  const CREATE_NO_WINDOW: u32 = 0x0800_0000;
  match std::process::Command::new("cmd.exe")
    .args(["/c", "exit"])
    .creation_flags(CREATE_NO_WINDOW)
    .spawn()
  {
    Ok(mut child) => {
      let _ = child.wait();
      log_startup("[diag] 子进程创建：成功");
    }
    Err(error) => log_startup(&format!("[diag] 子进程创建：失败 {error}")),
  }
}

#[cfg(not(windows))]
fn log_process_environment() {}

/// 启动日志路径：%LOCALAPPDATA%\CatLibrary\startup.log
///
/// 桌面端双击启动时没有控制台，panic 信息会直接丢掉。这个日志是出问题时唯一的线索。
fn startup_log_path() -> PathBuf {
  let base = env::var_os("LOCALAPPDATA")
    .map(PathBuf::from)
    .unwrap_or_else(env::temp_dir);
  let dir = base.join("CatLibrary");
  let _ = fs::create_dir_all(&dir);
  dir.join("startup.log")
}

fn log_startup(message: &str) {
  let line = format!("[{}] {}\n", now_timestamp(), message);
  if let Ok(mut file) = fs::OpenOptions::new()
    .create(true)
    .append(true)
    .open(startup_log_path())
  {
    let _ = file.write_all(line.as_bytes());
  }
}

/// 把 log crate 的输出（wry、tauri、WebView2 的报错都在这里）接到启动日志上。
struct StartupFileLogger;

impl log::Log for StartupFileLogger {
  fn enabled(&self, _metadata: &log::Metadata) -> bool {
    true
  }

  fn log(&self, record: &log::Record) {
    log_startup(&format!(
      "{} [{}] {}",
      record.level(),
      record.target(),
      record.args()
    ));
  }

  fn flush(&self) {}
}

static STARTUP_LOGGER: StartupFileLogger = StartupFileLogger;

/// 安装 panic 钩子：把 panic 位置、消息与调用栈写进启动日志。
fn install_startup_logging() {
  log_startup(&format!("=== 进程启动 pid={} ===", std::process::id()));

  let _ = log::set_logger(&STARTUP_LOGGER);
  log::set_max_level(log::LevelFilter::Trace);
  log::info!("[lib] 日志系统已接入");

  std::panic::set_hook(Box::new(|info| {
    let location = info
      .location()
      .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
      .unwrap_or_else(|| "unknown".to_string());
    let payload = if let Some(text) = info.payload().downcast_ref::<&str>() {
      (*text).to_string()
    } else if let Some(text) = info.payload().downcast_ref::<String>() {
      text.clone()
    } else {
      "未知 panic 载荷".to_string()
    };
    log_startup(&format!("PANIC {location}: {payload}"));
    log_startup(&format!(
      "backtrace:\n{}",
      std::backtrace::Backtrace::force_capture()
    ));
  }));
}

/// 创建主窗口。
///
/// 保留图形渲染兜底；使用独立、稳定的用户数据目录隔离旧缓存。
fn build_main_window<M: tauri::Manager<tauri::Wry>>(
  manager: &M,
  data_directory: PathBuf,
) -> tauri::Result<tauri::WebviewWindow<tauri::Wry>> {
  WebviewWindowBuilder::new(manager, "main", WebviewUrl::App("index.html".into()))
    .title("Cat Library")
    .inner_size(1440.0, 900.0)
    .min_inner_size(1200.0, 760.0)
    .decorations(false)
    .resizable(true)
    .shadow(false)
    // 透明窗口在 Windows 上会禁用文件拖放（wry 合成模式无子窗口可挂 OLE 拖放目标），
    // 而应用本身有不透明背景图，去掉透明视觉无差异
    .transparent(false)
    .additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI --ignore-gpu-blocklist --enable-unsafe-swiftshader --enable-gpu-rasterization")
    .data_directory(data_directory)
    .build()
}

/// 新版隔离浏览器缓存，只在首次创建前迁移本地持久化数据。
/// 原目录保留不动；迁移失败中止启动，避免静默丢失收藏和设置。
fn prepare_webview_data_dir(app_data: &Path) -> std::io::Result<PathBuf> {
  let target = app_data.join("webview-data-v3");
  let marker = target.join("catlibrary-storage-migrated");
  if !marker.exists() {
    let legacy = app_data.join("webview-data").join("EBWebView").join("Default");
    let destination = target.join("EBWebView").join("Default");
    fs::create_dir_all(&destination)?;
    for name in ["Local Storage", "IndexedDB"] {
      let source = legacy.join(name);
      if source.is_dir() {
        fs::create_dir_all(destination.join(name))?;
        copy_dir_contents(&source, &destination.join(name))
          .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
      }
    }
    fs::write(&marker, b"CatLibrary 0.1.1 storage migration complete")?;
    log_startup("已迁移收藏与设置，旧浏览器数据原样保留");
  }
  Ok(target)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
  install_startup_logging();
  log_startup("run(): 开始初始化");
  log_process_environment();


  if other_instance_running() {
    log_startup("run(): 检测到已有实例，本次启动退出");
    show_error_dialog(
      "Cat Library 已在运行",
      "已经有一个 Cat Library 在运行了（它可能没有显示窗口）。\n\n\
       请打开任务管理器，结束所有 cat_library.exe 进程，然后再启动。",
    );
    std::process::exit(0);
  }

  let result = tauri::Builder::default()
    .plugin(tauri_plugin_dialog::init())
    .invoke_handler(tauri::generate_handler![
      scan_library,
      resolve_initial_resource_root,
      read_backup_settings,
      prepare_portable_backup,
      verify_content_password,
      save_library_metadata,
      add_library_items,
      add_comic_chapter,
      scan_comic_pages,
      move_image_to_collection,
      scan_image_pages,
      read_image_base64,
      save_comic_translation,
      delete_comic_translation,
      rename_comic_chapter,
      reorder_comic_chapters,
      extract_comic_chapter,
      delete_comic_chapter,
      delete_library_item,
      batch_create_reports_from_folders,
      read_report_markdown,
      list_video_subtitles,
      list_video_danmaku,
      load_video_danmaku,
      load_video_subtitle,
      rename_library_item,
      compute_live2d_occlusion,
      load_live2d_layers,
      save_live2d_layers,
      list_live2d_base_images,
      load_live2d_annotation,
      save_live2d_annotation,
      apply_annotation_to_manifest,
      mobile_server::start_mobile_access,
      mobile_server::update_mobile_filter,
      mobile_server::stop_mobile_access,
      mobile_server::mobile_access_status,
      save_page_snapshot,
      capture_screen_instant,
      save_crop_screenshot,
      remove_temp_screenshot,
      set_keep_awake,
      open_game_folder,
      create_game_group,
      launch_game,
      bind_game_executable,
      get_game_launch,
      find_game_executables,
      list_game_covers,
      add_game_covers,
      delete_game_cover,
      list_music_tracks,
      set_music_cover,
      delete_music_cover,
      list_video_tracks,
      set_video_cover,
      delete_video_cover,
      list_novel_chapters,
      read_novel_text,
      list_live2d_sources,
      create_live2d_group,
      add_live2d_psd,
      add_live2d_model,
      remove_live2d_psd,
      remove_live2d_model,
      save_live2d_cover,
      add_wallpaper_to_images,
      bulk_update_metadata,
      set_item_cover,
      list_reports,
      save_report,
      delete_report,
      import_report_folder,
      list_report_assets
    ])
    .setup(|app| {
      log_startup("setup(): 开始");

      let app_data = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| env::current_dir().unwrap_or_default());

      let runtime_root = prepare_webview_data_dir(&app_data)?;
      fs::create_dir_all(&runtime_root)?;
      log_startup(&format!("setup(): WebView 数据目录 = {}", runtime_root.display()));

      build_main_window(app, runtime_root).map_err(|error| {
        log_startup(&format!("setup(): 创建窗口失败：{error}"));
        error
      })?;

      log_startup("setup(): 主窗口创建完成");

      // 健康检查：WebView2 创建失败时 Tauri 只写一条 log 就继续跑，
      // 窗口会永远停在 visible=false，用户只看到“闪一下”。
      // 这里主动发现并明确告知，同时退出，避免又留下一个占着数据目录的幽灵进程。
      let watch_handle = app.handle().clone();
      std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let Some(window) = watch_handle.get_webview_window("main") else {
          log_startup("[health] 主窗口已不存在");
          return;
        };
        match window.url() {
          Ok(url) => log_startup(&format!("[health] 页面地址 = {url}")),
          Err(error) => {
            log_startup(&format!("[health] WebView 创建失败：{error}"));
            show_error_dialog(
              "Cat Library 启动失败",
              "窗口的浏览器内核（WebView2）没能创建成功，界面无法显示。\n\n\
               本次启动的具体原因已写入：\n%LOCALAPPDATA%\\CatLibrary\\startup.log\n\n\
               可以先试：重启电脑后再次启动；如果仍然失败，请把上面那个日志文件发给开发者。",
            );
            std::process::exit(1);
          }
        }
      });

      Ok(())
    })
    .run(tauri::generate_context!());

  match result {
    Ok(()) => log_startup("run(): 事件循环正常结束"),
    Err(error) => log_startup(&format!("run(): 事件循环返回错误：{error}")),
  }
}
#[cfg(test)]
mod startup_profile_tests {
  use super::*;
  #[test]
  fn migrates_storage_once_without_copying_cache_or_mutating_legacy() {
    let root = std::env::temp_dir().join(format!("migration-test-{}-{}", std::process::id(), now_timestamp()));
    let legacy = root.join("webview-data/EBWebView/Default");
    fs::create_dir_all(legacy.join("Local Storage/leveldb")).unwrap();
    fs::create_dir_all(legacy.join("Cache")).unwrap();
    fs::write(legacy.join("Local Storage/leveldb/settings"), b"saved-settings").unwrap();
    fs::write(legacy.join("Cache/old"), b"old-cache").unwrap();
    let target = prepare_webview_data_dir(&root).unwrap();
    let settings = target.join("EBWebView/Default/Local Storage/leveldb/settings");
    assert_eq!(fs::read(&settings).unwrap(), b"saved-settings");
    assert!(!target.join("EBWebView/Default/Cache").exists());
    fs::write(&settings, b"new-settings").unwrap();
    assert_eq!(prepare_webview_data_dir(&root).unwrap(), target);
    assert_eq!(fs::read(&settings).unwrap(), b"new-settings");
    assert_eq!(fs::read(legacy.join("Local Storage/leveldb/settings")).unwrap(), b"saved-settings");
    fs::remove_dir_all(root).unwrap();
  }
}

#[tauri::command]
fn verify_content_password(password: String) -> bool {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(password.as_bytes()))
        == "19e3ca5b2ffc8791ed644c18348df1eb30f3e4ead5609fcea4f507a154cf4293"
}

#[tauri::command]
fn prepare_portable_backup(
    app: AppHandle,
    resource_root: String,
    settings_json: String,
) -> Result<String, String> {
    let root = PathBuf::from(&resource_root);
    if !root.is_dir() {
        return Err("资源目录不存在，请先确认设置".into());
    }
    let settings: serde_json::Value =
        serde_json::from_str(&settings_json).map_err(|e| e.to_string())?;
    let parent = root.parent().ok_or("无法确定资源库父目录")?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let dir = parent
        .join("data")
        .join("backup-checkpoints")
        .join(stamp.to_string());
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(
        dir.join("web-settings.json"),
        serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let metadata = load_library_metadata(&app, &root)?;
    fs::write(
        dir.join("metadata.json"),
        serde_json::to_vec_pretty(&metadata).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let guide=format!("备份准备完成。此操作只保存设置快照，不复制庞大素材。\n请正常退出应用后，把整个资源库父文件夹复制到移动硬盘：{}\n实际资源目录：{}\n当前程序位置：{}\n若程序不在上述父文件夹内，也要一并备份程序所在文件夹。\n设置/收藏/画板快照（新电脑可在设置中选择恢复）：{}\n外部引用的素材仍需单独复制；此按钮不保证外部文件已被包含。请保留原目录，使用复制而不是剪切。\n",parent.display(),root.display(),exe.display(),dir.display());
    fs::write(dir.join("备份说明.txt"), &guide).map_err(|e| e.to_string())?;
    Ok(guide)
}

fn move_image_checked(
    root: &Path,
    source_group: &str,
    target_group: &str,
    source_path: &Path,
) -> Result<PathBuf, String> {
    for id in [source_group, target_group] {
        let mut c = Path::new(id).components();
        if !matches!(c.next(), Some(std::path::Component::Normal(_))) || c.next().is_some() {
            return Err("合集路径不合法".into());
        }
    }
    if source_group == target_group {
        return Err("请选择其他合集".into());
    }
    let images = root
        .join("images")
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let from = images
        .join(source_group)
        .join("source")
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let target_group_path = images
        .join(target_group)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !from.starts_with(&images) || !target_group_path.starts_with(&images) {
        return Err("合集不能位于图片库之外".into());
    }
    let source = source_path.canonicalize().map_err(|e| e.to_string())?;
    if !source.is_file() || !source.starts_with(&from) || !has_extension(&source, IMAGE_EXTENSIONS)
    {
        return Err("只能移动来源合集内的图片原文件".into());
    }
    let to_dir = target_group_path.join("source");
    fs::create_dir_all(&to_dir).map_err(|e| e.to_string())?;
    let to_dir = to_dir.canonicalize().map_err(|e| e.to_string())?;
    if !to_dir.starts_with(&target_group_path) {
        return Err("目标路径越界".into());
    }
    let to = to_dir.join(source.file_name().ok_or("文件名无效")?);
    if to.exists() {
        return Err("目标已有同名文件，未移动或覆盖".into());
    }
    let copied = (|| -> Result<(), String> {
        use std::io;
        let mut input = fs::File::open(&source).map_err(|e| e.to_string())?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&to)
            .map_err(|e| e.to_string())?;
        if let Err(e) = io::copy(&mut input, &mut output).and_then(|_| output.sync_all()) {
            let _ = fs::remove_file(&to);
            return Err(e.to_string());
        }
        Ok(())
    })();
    copied.map_err(|e| format!("移动未完成，原文件保留：{e}"))?;
    if let Err(e) = fs::remove_file(&source) {
        let _ = fs::remove_file(&to);
        return Err(format!("原文件未删除，已取消移动：{e}"));
    }
    Ok(to)
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MoveImageResult {
  path: String,
  source_group_removed: bool,
}

#[tauri::command]
fn move_image_to_collection(
    app: AppHandle,
    resource_root: String,
    source_group: String,
    target_group: String,
    source_path: String,
) -> Result<MoveImageResult, String> {
    let root = PathBuf::from(resource_root);
    // 图片本身没有独立分级，跟着所在合集走；用户主动移入哪个合集就接受那个合集的分级
    let moved = move_image_checked(&root, &source_group, &target_group, Path::new(&source_path))?;

    // 源合集被搬空后自动清理，避免列表里留下空卡片
    let mut source_group_removed = false;
    let source_dir = root.join("images").join(&source_group);
    if is_dir_empty(&source_dir.join("source")) {
        let _ = fs::remove_dir_all(&source_dir);
        if let Ok(mut metadata) = load_library_metadata(&app, &root) {
            if metadata.remove(&format!("images/{source_group}")).is_some() {
                let _ = write_library_metadata(&app, &root, &metadata);
            }
        }
        source_group_removed = true;
    }

    Ok(MoveImageResult {
        path: path_to_string(moved),
        source_group_removed,
    })
}

fn save_video_cover_checked(
    root: &Path,
    group_id: &str,
    image: &CoverImageInput,
) -> Result<PathBuf, String> {
    let mut c = Path::new(group_id).components();
    if !matches!(c.next(), Some(std::path::Component::Normal(_))) || c.next().is_some() {
        return Err("视频合集路径不合法".into());
    }
    let videos = root
        .join("videos")
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let group = videos
        .join(group_id)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !group.starts_with(&videos) {
        return Err("视频合集越界".into());
    }
    let bytes = decode_base64(&image.data)?;
    if bytes.is_empty() {
        return Err("封面不能为空".into());
    }
    let cover_dir = group.join("cover");
    fs::create_dir_all(&cover_dir).map_err(|e| e.to_string())?;
    let cover_dir = cover_dir.canonicalize().map_err(|e| e.to_string())?;
    if !cover_dir.starts_with(&group) {
        return Err("封面目录越界".into());
    }
    let previous = collect_matching_files(&cover_dir, IMAGE_EXTENSIONS, 0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let file = cover_dir.join(format!(
        "cover_{}_{}",
        stamp,
        sanitize_file_name(&image.name)
    ));
    let temp = cover_dir.join(format!(".pending-{stamp}"));
    fs::write(&temp, bytes).map_err(|e| e.to_string())?;
    if let Err(e) = fs::rename(&temp, &file) {
        let _ = fs::remove_file(temp);
        return Err(e.to_string());
    }
    for old in previous {
        if old != file {
            let _ = fs::remove_file(old);
        }
    }
    Ok(file)
}
#[tauri::command]
fn read_backup_settings(path: String) -> Result<String, String> {
    let p = Path::new(&path);
    if p.file_name().and_then(|s| s.to_str()) != Some("web-settings.json") {
        return Err("请选择备份检查点内的web-settings.json".into());
    }
    if fs::metadata(p).map_err(|e| e.to_string())?.len() > 50 * 1024 * 1024 {
        return Err("设置文件过大".into());
    }
    let text = fs::read_to_string(p).map_err(|e| e.to_string())?;
    let values: HashMap<String, Option<String>> =
        serde_json::from_str(&text).map_err(|e| e.to_string())?;
    serde_json::to_string(&values).map_err(|e| e.to_string())
}
#[cfg(test)]
mod library_upgrade_tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let p = env::temp_dir().join(format!(
                "catlibrary-upgrade-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            assert!(self.0.starts_with(env::temp_dir()));
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn existing_ratings_migrate_once_and_keep_original_backup() {
        let f = Fixture::new();
        let p = f.0.join("metadata.json");
        let original =
            r#"{"images/a":{"rating":0,"title":"全年龄旧标记"},"videos/b":{"adult":false}}"#;
        fs::write(&p, original).unwrap();
        let mut first = load_classified_metadata(&p).unwrap();
        assert!(first.values().all(|e| rating_of(e) == 2));
        assert_eq!(
            fs::read_to_string(p.with_extension("before-adult-default.json")).unwrap(),
            original
        );
        first.get_mut("images/a").unwrap().rating = Some(0);
        write_metadata_file(&p, &serde_json::to_string(&first).unwrap()).unwrap();
        assert_eq!(
            rating_of(
                load_classified_metadata(&p)
                    .unwrap()
                    .get("images/a")
                    .unwrap()
            ),
            0
        );
        assert_eq!(rating_of(&LibraryMetadataEntry::default()), 2);
    }
    #[test]
    fn moves_one_image_without_touching_other_files() {
        let f = Fixture::new();
        for d in ["images/a/source", "images/b/source"] {
            fs::create_dir_all(f.0.join(d)).unwrap();
        }
        let from = f.0.join("images/a/source/one.png");
        fs::write(&from, b"selected-image").unwrap();
        fs::write(f.0.join("images/a/source/two.png"), b"other-image").unwrap();
        let to = move_image_checked(&f.0, "a", "b", &from).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read(to).unwrap(), b"selected-image");
        assert_eq!(
            fs::read(f.0.join("images/a/source/two.png")).unwrap(),
            b"other-image"
        );
    }
    #[test]
    fn refuses_collision_and_outside_paths_without_data_loss() {
        let f = Fixture::new();
        for d in ["images/a/source", "images/b/source"] {
            fs::create_dir_all(f.0.join(d)).unwrap();
        }
        let from = f.0.join("images/a/source/one.png");
        fs::write(&from, b"original").unwrap();
        let dest = f.0.join("images/b/source/one.png");
        fs::write(&dest, b"keep-target").unwrap();
        assert!(move_image_checked(&f.0, "a", "b", &from).is_err());
        assert_eq!(fs::read(&from).unwrap(), b"original");
        assert_eq!(fs::read(dest).unwrap(), b"keep-target");
        assert!(move_image_checked(&f.0, "a", "../b", &from).is_err());
        let outside = f.0.join("outside.png");
        fs::write(&outside, b"outside").unwrap();
        assert!(move_image_checked(&f.0, "a", "b", &outside).is_err());
        assert!(outside.exists());
    }
    #[test]
    fn invalid_cover_cannot_delete_existing_cover() {
        let f = Fixture::new();
        let cover = f.0.join("videos/a/cover");
        fs::create_dir_all(&cover).unwrap();
        fs::write(cover.join("old.png"), b"old-cover").unwrap();
        let input = CoverImageInput {
            name: "frame.png".into(),
            data: "%%%".into(),
        };
        assert!(save_video_cover_checked(&f.0, "a", &input).is_err());
        assert_eq!(fs::read(cover.join("old.png")).unwrap(), b"old-cover");
    }
    #[test]
    fn successful_cover_replaces_only_after_write() {
        let f = Fixture::new();
        let cover = f.0.join("videos/a/cover");
        fs::create_dir_all(&cover).unwrap();
        fs::write(cover.join("old.png"), b"old-cover").unwrap();
        let input = CoverImageInput {
            name: "frame.png".into(),
            data: "aGVsbG8=".into(),
        };
        let p = save_video_cover_checked(&f.0, "a", &input).unwrap();
        assert_eq!(fs::read(p).unwrap(), b"hello");
        assert!(!cover.join("old.png").exists());
    }
    #[test]
    fn backup_snapshot_validates_shape_and_file_name() {
        let f = Fixture::new();
        let p = f.0.join("web-settings.json");
        fs::write(&p, r#"{"zerocat-settings":"stored","reader":"saved"}"#).unwrap();
        assert!(read_backup_settings(path_to_string(p.clone()))
            .unwrap()
            .contains("stored"));
        fs::write(&p, r#"{"bad":42}"#).unwrap();
        assert!(read_backup_settings(path_to_string(p)).is_err());
        assert!(read_backup_settings(path_to_string(f.0.join("metadata.json"))).is_err());
    }
}

/* ---------------- 字幕 ---------------- */

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SubtitleTrackPayload {
  name: String,
  path: String,
  format: String,
}

const SUBTITLE_EXTENSIONS: &[&str] = &["ass", "ssa", "srt", "vtt"];

/// 列出与某个视频放在同一目录下的外挂字幕（同名优先）
#[tauri::command]
fn list_video_subtitles(video_path: String) -> Result<Vec<SubtitleTrackPayload>, String> {
  let path = PathBuf::from(&video_path);
  let dir = path.parent().ok_or_else(|| "视频路径不合法".to_string())?;
  let stem = path
    .file_stem()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();

  let mut tracks: Vec<SubtitleTrackPayload> = Vec::new();
  let entries = fs::read_dir(dir).map_err(|error| error.to_string())?;
  for entry in entries.flatten() {
    let file = entry.path();
    if !file.is_file() || !has_extension(&file, SUBTITLE_EXTENSIONS) {
      continue;
    }
    let name = file
      .file_stem()
      .and_then(|value| value.to_str())
      .unwrap_or("字幕")
      .to_string();
    let format = file
      .extension()
      .and_then(|value| value.to_str())
      .unwrap_or("srt")
      .to_ascii_lowercase();
    tracks.push(SubtitleTrackPayload {
      name,
      path: path_to_string(file),
      format,
    });
  }

  // 与视频同名的字幕排最前，其余按名字排序
  tracks.sort_by(|left, right| {
    let left_same = !stem.is_empty() && left.name == stem;
    let right_same = !stem.is_empty() && right.name == stem;
    right_same
      .cmp(&left_same)
      .then_with(|| left.name.cmp(&right.name))
  });
  Ok(tracks)
}

/// 把外挂字幕转成 WebVTT 文本（网页播放器只能吃 vtt）
#[tauri::command]
fn load_video_subtitle(path: String) -> Result<String, String> {
  let file = PathBuf::from(&path);
  let bytes = fs::read(&file).map_err(|error| error.to_string())?;
  let text = decode_text_bytes(&bytes);
  let format = file
    .extension()
    .and_then(|value| value.to_str())
    .unwrap_or("srt")
    .to_ascii_lowercase();
  match format.as_str() {
    "vtt" => Ok(if text.trim_start().starts_with("WEBVTT") {
      text
    } else {
      format!("WEBVTT\n\n{text}")
    }),
    "ass" | "ssa" => Ok(ass_to_vtt(&text)),
    _ => Ok(srt_to_vtt(&text)),
  }
}

fn srt_to_vtt(text: &str) -> String {
  let mut out = String::from("WEBVTT\n\n");
  for line in text.replace("\r\n", "\n").lines() {
    let trimmed = line.trim_end();
    if trimmed.contains("-->") {
      out.push_str(&trimmed.replace(',', "."));
    } else {
      out.push_str(trimmed);
    }
    out.push('\n');
  }
  out
}

/// ASS/SSA 转 VTT：只保留时间轴和文字，丢弃样式（网页播放器不支持 ASS 特效）
fn ass_to_vtt(text: &str) -> String {
  let mut out = String::from("WEBVTT\n\n");
  let mut in_events = false;
  let mut start_index = 1usize;
  let mut end_index = 2usize;
  let mut text_index = 9usize;

  for line in text.replace("\r\n", "\n").lines() {
    let trimmed = line.trim();
    if trimmed.starts_with('[') {
      in_events = trimmed.eq_ignore_ascii_case("[Events]");
      continue;
    }
    if !in_events {
      continue;
    }
    if let Some(rest) = trimmed.strip_prefix("Format:") {
      let fields: Vec<String> = rest
        .split(',')
        .map(|field| field.trim().to_ascii_lowercase())
        .collect();
      for (index, field) in fields.iter().enumerate() {
        match field.as_str() {
          "start" => start_index = index,
          "end" => end_index = index,
          "text" => text_index = index,
          _ => {}
        }
      }
      continue;
    }
    let body = if let Some(rest) = trimmed.strip_prefix("Dialogue:") {
      rest
    } else {
      continue;
    };

    let parts: Vec<&str> = body.splitn(text_index + 1, ',').collect();
    if parts.len() <= text_index.max(end_index) {
      continue;
    }
    let start = ass_time_to_vtt(parts.get(start_index).copied().unwrap_or(""));
    let end = ass_time_to_vtt(parts.get(end_index).copied().unwrap_or(""));
    if start.is_empty() || end.is_empty() {
      continue;
    }
    let raw_text = parts.get(text_index).copied().unwrap_or("");
    let cleaned = clean_ass_text(raw_text);
    if cleaned.is_empty() {
      continue;
    }
    out.push_str(&format!("{start} --> {end}\n{cleaned}\n\n"));
  }

  out
}

fn ass_time_to_vtt(value: &str) -> String {
  // 0:00:01.23 → 00:00:01.230
  let value = value.trim();
  let mut parts = value.split(':');
  let hours = parts.next().unwrap_or("0").trim().parse::<u64>().unwrap_or(0);
  let minutes = parts.next().unwrap_or("0").trim().parse::<u64>().unwrap_or(0);
  let seconds_raw = parts.next().unwrap_or("0").trim();
  let (seconds, millis) = match seconds_raw.split_once('.') {
    Some((sec, frac)) => {
      let sec = sec.parse::<u64>().unwrap_or(0);
      let frac = format!("{frac:0<3}");
      (sec, frac[..3].parse::<u64>().unwrap_or(0))
    }
    None => (seconds_raw.parse::<u64>().unwrap_or(0), 0),
  };
  format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}

fn clean_ass_text(raw: &str) -> String {
  let mut out = String::new();
  let mut depth = 0usize;
  let mut chars = raw.chars().peekable();
  while let Some(ch) = chars.next() {
    match ch {
      '{' => depth += 1,
      '}' => depth = depth.saturating_sub(1),
      '\\' if depth == 0 => match chars.peek() {
        Some('N') | Some('n') => {
          chars.next();
          out.push('\n');
        }
        Some('h') => {
          chars.next();
          out.push(' ');
        }
        _ => out.push('\\'),
      },
      _ if depth == 0 => out.push(ch),
      _ => {}
    }
  }
  out.replace('\u{00a0}', " ").trim().to_string()
}

#[cfg(test)]
mod subtitle_tests {
  use super::*;

  #[test]
  fn converts_ass_dialogues_and_drops_style_tags() {
    let ass = "[Script Info]\nTitle: test\n\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,{\\i1}你好\\N世界{\\i0}\nDialogue: 0,0:01:02.10,0:01:04.00,Default,,0,0,0,,包含,逗号的台词\nComment: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,这一行要忽略\n";
    let vtt = ass_to_vtt(ass);
    assert!(vtt.starts_with("WEBVTT"));
    assert!(vtt.contains("00:00:01.000 --> 00:00:03.500"));
    assert!(vtt.contains("你好\n世界"));
    assert!(!vtt.contains("\\i1"));
    // 文本里的逗号不能被字段切分吃掉
    assert!(vtt.contains("包含,逗号的台词"));
    // Comment 行不输出
    assert!(!vtt.contains("这一行要忽略"));
  }

  #[test]
  fn converts_srt_timestamps_to_vtt() {
    let srt = "1\n00:00:01,000 --> 00:00:04,000\n第一句\n\n2\n00:00:05,500 --> 00:00:07,000\n第二句\n";
    let vtt = srt_to_vtt(srt);
    assert!(vtt.starts_with("WEBVTT"));
    assert!(vtt.contains("00:00:01.000 --> 00:00:04.000"));
    assert!(vtt.contains("第二句"));
  }
}

/* ---------------- 弹幕（bilibili XML） ---------------- */

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DanmakuTrackPayload {
  name: String,
  path: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DanmakuItem {
  /// 出现时间（秒）
  time: f64,
  /// 1-3 滚动、4 底部、5 顶部、6 逆向滚动
  mode: u8,
  /// 字号（b 站默认 25）
  size: u8,
  /// #rrggbb
  color: String,
  text: String,
}

/// 列出与视频同目录的弹幕 XML（同名优先）
#[tauri::command]
fn list_video_danmaku(video_path: String) -> Result<Vec<DanmakuTrackPayload>, String> {
  let path = PathBuf::from(&video_path);
  let dir = path.parent().ok_or_else(|| "视频路径不合法".to_string())?;
  let stem = path
    .file_stem()
    .and_then(|value| value.to_str())
    .unwrap_or_default()
    .to_string();

  let mut tracks: Vec<DanmakuTrackPayload> = Vec::new();
  let entries = fs::read_dir(dir).map_err(|error| error.to_string())?;
  for entry in entries.flatten() {
    let file = entry.path();
    if !file.is_file() || !has_extension(&file, &["xml"]) {
      continue;
    }
    // 只认 b 站弹幕格式，避免把别的 xml 当弹幕
    let Ok(head) = fs::read_to_string(&file) else { continue };
    if !head.contains("<i>") || !head.contains("<d p=") {
      continue;
    }
    let name = file
      .file_stem()
      .and_then(|value| value.to_str())
      .unwrap_or("弹幕")
      .to_string();
    tracks.push(DanmakuTrackPayload {
      name,
      path: path_to_string(file),
    });
  }
  tracks.sort_by(|left, right| {
    let left_same = !stem.is_empty() && left.name == stem;
    let right_same = !stem.is_empty() && right.name == stem;
    right_same
      .cmp(&left_same)
      .then_with(|| left.name.cmp(&right.name))
  });
  Ok(tracks)
}

/// 解析 b 站弹幕 XML：p="时间,模式,字号,颜色,时间戳,池,用户,行号"，正文在标签之间
#[tauri::command]
fn load_video_danmaku(path: String) -> Result<Vec<DanmakuItem>, String> {
  let bytes = fs::read(&path).map_err(|error| error.to_string())?;
  let text = decode_text_bytes(&bytes);
  Ok(parse_danmaku_xml(&text))
}

/// 解析 b 站弹幕 XML（拆出来便于单测）
fn parse_danmaku_xml(text: &str) -> Vec<DanmakuItem> {
  let mut items: Vec<DanmakuItem> = Vec::new();

  for chunk in text.split("<d p=\"").skip(1) {
    let Some((attrs, rest)) = chunk.split_once("\">") else { continue };
    let Some(body) = rest.split_once("</d>").map(|pair| pair.0) else { continue };

    let fields: Vec<&str> = attrs.split(',').collect();
    if fields.len() < 4 {
      continue;
    }
    let time = fields[0].parse::<f64>().unwrap_or(-1.0);
    if !(0.0..=86400.0).contains(&time) {
      continue;
    }
    let mode = fields[1].parse::<u8>().unwrap_or(1);
    if !(1..=6).contains(&mode) {
      continue;
    }
    let size = fields[2].parse::<u8>().unwrap_or(25).clamp(12, 48);
    let color_value = fields[3].parse::<u32>().unwrap_or(0xFFFFFF);
    let color = format!(
      "#{:02x}{:02x}{:02x}",
      (color_value >> 16) & 0xFF,
      (color_value >> 8) & 0xFF,
      color_value & 0xFF
    );
    let content = unescape_xml(body).trim().to_string();
    if content.is_empty() {
      continue;
    }
    items.push(DanmakuItem {
      time,
      mode,
      size,
      color,
      text: content,
    });
  }

  items.sort_by(|left, right| left.time.partial_cmp(&right.time).unwrap_or(std::cmp::Ordering::Equal));
  // 太密集时抽样，避免一次塞给前端几万条
  const MAX_ITEMS: usize = 20000;
  if items.len() > MAX_ITEMS {
    let step = items.len() as f64 / MAX_ITEMS as f64;
    let mut sampled = Vec::with_capacity(MAX_ITEMS);
    let mut cursor = 0.0f64;
    while (cursor as usize) < items.len() && sampled.len() < MAX_ITEMS {
      sampled.push(items[cursor as usize].clone());
      cursor += step;
    }
    return sampled;
  }
  items
}

fn unescape_xml(raw: &str) -> String {
  raw
    .replace("&lt;", "<")
    .replace("&gt;", ">")
    .replace("&quot;", "\"")
    .replace("&apos;", "'")
    .replace("&amp;", "&")
}

#[cfg(test)]
mod danmaku_tests {
  use super::*;

  #[test]
  fn parses_bilibili_xml() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?><i><chatserver>chat.bilibili.com</chatserver>
<d p="12.5,1,25,16777215,1700000000,0,abc,1">第一条 &amp; 带转义</d>
<d p="30.25,5,18,16711680,1700000001,0,def,2">顶部红色</d>
<d p="40,7,25,0,1700000002,0,ghi,3">高级弹幕要忽略</d>
<d p="50,1,25,0,1700000003,0,jkl,4"></d>
</i>"#;
    let items = parse_danmaku_xml(xml);
    assert_eq!(items.len(), 2);
    assert!((items[0].time - 12.5).abs() < 0.001);
    assert_eq!(items[0].mode, 1);
    assert_eq!(items[0].color, "#ffffff");
    assert_eq!(items[0].text, "第一条 & 带转义");
    assert_eq!(items[1].mode, 5);
    assert_eq!(items[1].color, "#ff0000");
    assert_eq!(items[1].text, "顶部红色");
  }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchReportItem {
  report_id: String,
  title: String,
  /// 正文 markdown（没有就是 None）
  markdown: Option<String>,
  /// markdown 相对导入根目录的路径，用于解析图片引用
  markdown_relative_path: String,
  root: String,
  assets: Vec<ReportAssetPayload>,
}

/// 批量建报道：把一个父目录下的每个子文件夹，各自建成一篇报道并导入素材。
#[tauri::command]
fn batch_create_reports_from_folders(
  resource_root: String,
  parent_folder: String,
) -> Result<Vec<BatchReportItem>, String> {
  let root = PathBuf::from(&resource_root);
  let parent = PathBuf::from(&parent_folder);
  if !parent.is_dir() {
    return Err("请选择一个包含多个子文件夹的目录".to_string());
  }

  let mut folders: Vec<PathBuf> = fs::read_dir(&parent)
    .map_err(|error| error.to_string())?
    .flatten()
    .map(|entry| entry.path())
    .filter(|path| path.is_dir())
    .collect();
  folders.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
  if folders.is_empty() {
    return Err("这个目录下没有子文件夹".to_string());
  }

  let stamp = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|value| value.as_millis() as u64)
    .unwrap_or_default();

  let mut results = Vec::new();
  for (index, folder) in folders.iter().enumerate() {
    let title = folder
      .file_name()
      .map(|name| name.to_string_lossy().to_string())
      .unwrap_or_else(|| format!("报道 {}", index + 1));
    let report_id = format!("{:x}-{:04x}", stamp, index + 1);

    let source_root = report_dir(&root, &report_id).join("source");
    fs::create_dir_all(&source_root).map_err(|error| error.to_string())?;
    let target = source_root.join(&title);
    fs::create_dir_all(&target).map_err(|error| error.to_string())?;
    copy_dir_contents(folder, &target).map_err(|error| error.to_string())?;

    let mut assets = Vec::new();
    collect_report_assets(&target, &target, &mut assets)?;

    // 找正文：优先「正文.md」，否则取根目录第一个 md
    let mut markdown: Option<String> = None;
    let mut markdown_relative_path = String::new();
    let preferred = target.join("正文.md");
    let md_path = if preferred.is_file() {
      Some(preferred)
    } else {
      fs::read_dir(&target).ok().and_then(|entries| {
        entries
          .flatten()
          .map(|entry| entry.path())
          .find(|path| path.is_file() && has_extension(path, &["md", "markdown"]))
      })
    };
    if let Some(path) = md_path {
      if let Ok(bytes) = fs::read(&path) {
        markdown = Some(decode_text_bytes(&bytes));
        markdown_relative_path = path
          .strip_prefix(&target)
          .map(|value| value.to_string_lossy().replace('\\', "/"))
          .unwrap_or_default();
      }
    }

    results.push(BatchReportItem {
      report_id,
      title,
      markdown,
      markdown_relative_path,
      root: path_to_string(target),
      assets,
    });
  }

  Ok(results)
}

#[cfg(test)]
mod batch_report_tests {
  use super::*;

  #[test]
  fn creates_one_report_per_subfolder() {
    let root = std::env::temp_dir().join(format!("catlib-batch-report-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let parent = root.join("parent");
    for name in ["set-a", "set-b"] {
      let dir = parent.join(name);
      fs::create_dir_all(dir.join("pics")).expect("mkdir");
      fs::write(dir.join("body.md"), "# title\n\n![](pics/01.jpg)\n").expect("md");
      fs::write(dir.join("pics").join("01.jpg"), vec![7u8; 16]).expect("jpg");
    }

    let items = batch_create_reports_from_folders(
      root.to_string_lossy().to_string(),
      parent.to_string_lossy().to_string(),
    )
    .expect("batch");

    assert_eq!(items.len(), 2);
    assert_eq!(items[0].title, "set-a");
    assert_eq!(items[1].title, "set-b");
    assert_eq!(items[0].markdown_relative_path, "body.md");
    assert!(items[0]
      .markdown
      .as_deref()
      .expect("markdown")
      .contains("pics/01.jpg"));
    assert!(items[0].assets.iter().any(|asset| asset.relative_path.ends_with("01.jpg")));
    // 素材已经实际复制进报道仓库
    assert!(Path::new(&items[0].root).join("body.md").is_file());
    assert!(Path::new(&items[0].root).join("pics").join("01.jpg").is_file());
    // 每个子文件夹拿到的 id 不同
    assert_ne!(items[0].report_id, items[1].report_id);

    let _ = fs::remove_dir_all(&root);
  }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportMarkdownPayload {
  text: String,
  relative_path: String,
}

/// 读取某篇报道自带的正文 markdown（用于重建内容块）
#[tauri::command]
fn read_report_markdown(
  resource_root: String,
  report_id: String,
) -> Result<Option<ReportMarkdownPayload>, String> {
  let root = PathBuf::from(&resource_root);
  let source_root = report_dir(&root, &report_id).join("source");
  if !source_root.is_dir() {
    return Ok(None);
  }

  // 优先「正文.md」，否则取第一个 .md
  let mut best: Option<PathBuf> = None;
  let mut fallback: Option<PathBuf> = None;
  fn walk(dir: &Path, best: &mut Option<PathBuf>, fallback: &mut Option<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
      let path = entry.path();
      if path.is_dir() {
        walk(&path, best, fallback);
      } else if has_extension(&path, &["md", "markdown"]) {
        let is_preferred = path
          .file_name()
          .and_then(|name| name.to_str())
          .map(|name| name == "正文.md")
          .unwrap_or(false);
        if is_preferred && best.is_none() {
          *best = Some(path);
        } else if fallback.is_none() {
          *fallback = Some(path);
        }
      }
    }
  }
  walk(&source_root, &mut best, &mut fallback);

  let Some(path) = best.or(fallback) else {
    return Ok(None);
  };
  let bytes = fs::read(&path).map_err(|error| error.to_string())?;
  let base = report_dir(&root, &report_id).join("source");
  let relative_path = path
    .strip_prefix(&base)
    .map(|value| value.to_string_lossy().replace('\\', "/"))
    .unwrap_or_else(|_| "正文.md".to_string());
  Ok(Some(ReportMarkdownPayload {
    text: decode_text_bytes(&bytes),
    relative_path,
  }))
}

/* ---------------- Live2D 标注工作台 ---------------- */

fn live2d_data_dir(root: &Path, group_id: &str) -> PathBuf {
  root.join("live2d").join(sanitize_file_name(group_id)).join("data")
}

/// 列出可作为基准图的候选（基准图.png 优先，其次封面、再其次各图层）
#[tauri::command]
fn list_live2d_base_images(resource_root: String, group_id: String) -> Result<Vec<String>, String> {
  let root = PathBuf::from(&resource_root);
  let group_dir = root.join("live2d").join(sanitize_file_name(&group_id));
  let mut out: Vec<String> = Vec::new();

  let mut push = |path: PathBuf, out: &mut Vec<String>| {
    if path.is_file() && has_extension(&path, IMAGE_EXTENSIONS) {
      let value = path_to_string(path);
      if !out.contains(&value) {
        out.push(value);
      }
    }
  };

  push(group_dir.join("source").join("rig").join("基准图.png"), &mut out);
  push(group_dir.join("cover").join("cover.png"), &mut out);
  if let Ok(entries) = fs::read_dir(group_dir.join("source").join("rig").join("art")) {
    let mut files: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    files.sort();
    for file in files {
      push(file, &mut out);
    }
  }
  if let Ok(entries) = fs::read_dir(group_dir.join("source")) {
    let mut files: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    files.sort();
    for file in files {
      push(file, &mut out);
    }
  }
  Ok(out)
}

/// 读取已有标注（没有就返回 null）
#[tauri::command]
fn load_live2d_annotation(
  resource_root: String,
  group_id: String,
) -> Result<Option<serde_json::Value>, String> {
  let root = PathBuf::from(&resource_root);
  let file = live2d_data_dir(&root, &group_id).join("annotations.json");
  if !file.is_file() {
    return Ok(None);
  }
  let bytes = fs::read(&file).map_err(|error| error.to_string())?;
  let value = serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|error| error.to_string())?;
  Ok(Some(value))
}

/// 保存标注到 library/live2d/<id>/data/annotations.json
#[tauri::command]
fn save_live2d_annotation(
  resource_root: String,
  group_id: String,
  payload: serde_json::Value,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let dir = live2d_data_dir(&root, &group_id);
  fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
  let content = serde_json::to_string_pretty(&payload).map_err(|error| error.to_string())?;
  let target = dir.join("annotations.json");
  let temp = dir.join("annotations.json.tmp");
  fs::write(&temp, content).map_err(|error| error.to_string())?;
  fs::rename(&temp, &target).map_err(|error| error.to_string())?;
  Ok(())
}

/// 把标注结果回填到 rig manifest 的 rigOptions（减少重复手填坐标）
#[tauri::command]
fn apply_annotation_to_manifest(
  resource_root: String,
  group_id: String,
) -> Result<String, String> {
  let root = PathBuf::from(&resource_root);
  let group_dir = root.join("live2d").join(sanitize_file_name(&group_id));
  let anno_path = group_dir.join("data").join("annotations.json");
  let manifest_path = group_dir.join("source").join("rig").join("manifest.json");

  let anno_text = fs::read_to_string(&anno_path).map_err(|_| "还没有标注数据".to_string())?;
  let anno: serde_json::Value =
    serde_json::from_str(&anno_text).map_err(|error| error.to_string())?;
  let manifest_text = fs::read_to_string(&manifest_path).map_err(|_| "找不到 rig manifest".to_string())?;
  let mut manifest: serde_json::Value =
    serde_json::from_str(&manifest_text).map_err(|error| error.to_string())?;

  let point = |key: &str| -> Option<(i64, i64)> {
    let value = anno.get("points")?.get(key)?;
    let x = value.get("x")?.as_f64()?;
    let y = value.get("y")?.as_f64()?;
    Some((x.round() as i64, y.round() as i64))
  };

  let mut applied: Vec<String> = Vec::new();
  let rig_options = manifest
    .get_mut("rigOptions")
    .and_then(|value| value.as_object_mut())
    .ok_or_else(|| "manifest 缺少 rigOptions".to_string())?;

  fn write_pair(
    rig: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    pair: (i64, i64),
  ) {
    rig.insert(key.to_string(), serde_json::json!([pair.0, pair.1]));
  }

  if let Some(value) = point("face.neck") {
    write_pair(rig_options, "headPivot", value);
    applied.push("headPivot".to_string());
  }
  if let Some(value) = point("mouth.center") {
    write_pair(rig_options, "mouthPivot", value);
    applied.push("mouthPivot".to_string());
  }
  if let Some(value) = point("hair.root") {
    write_pair(rig_options, "backHairPivot", value);
    applied.push("backHairPivot".to_string());
  }
  if let Some(left) = point("eye.l.pupil") {
    rig_options.insert(
      "eyeCenters".to_string(),
      serde_json::json!({
        "l": [left.0, left.1],
        "r": point("eye.r.pupil").map(|value| vec![value.0, value.1]).unwrap_or_else(|| vec![left.0, left.1])
      }),
    );
    applied.push("eyeCenters".to_string());
  }
  if let (Some(left), Some(right)) = (point("eye.l.pupil"), point("eye.r.pupil")) {
    let center = ((left.0 + right.0) / 2, (left.1 + right.1) / 2);
    write_pair(rig_options, "gazeCenter", center);
    applied.push("gazeCenter".to_string());
  }

  let options = serde_json::to_string_pretty(&manifest).map_err(|error| error.to_string())?;
  let temp = manifest_path.with_extension("json.tmp");
  fs::write(&temp, options).map_err(|error| error.to_string())?;
  fs::rename(&temp, &manifest_path).map_err(|error| error.to_string())?;

  if applied.is_empty() {
    return Ok("没有可回填的节点（至少标一下眼睛或嘴）".to_string());
  }
  Ok(format!("已回填：{}", applied.join("、")))
}

#[cfg(test)]
mod live2d_annotation_tests {
  use super::*;

  fn write_fixture() -> PathBuf {
    let root = std::env::temp_dir().join(format!("catlib-anno-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let rig = root.join("live2d").join("live2d_x").join("source").join("rig");
    fs::create_dir_all(&rig).expect("rig dir");
    fs::write(
      rig.join("manifest.json"),
      r#"{"schema":2,"rigOptions":{"headPivot":[1,1],"eyeCenters":{"l":[1,1],"r":[1,1]}}}"#,
    )
    .expect("manifest");
    let data = root.join("live2d").join("live2d_x").join("data");
    fs::create_dir_all(&data).expect("data dir");
    fs::write(
      data.join("annotations.json"),
      r#"{"version":1,"image":"x","canvas":{"w":100,"h":100},
          "points":{"face.neck":{"x":50,"y":40},"mouth.center":{"x":50,"y":60},
                    "hair.root":{"x":50,"y":20},"eye.l.pupil":{"x":60,"y":45},
                    "eye.r.pupil":{"x":40,"y":45}},
          "polygons":{},"invisible":{},"updatedAt":1}"#,
    )
    .expect("annotations");
    root
  }

  #[test]
  fn backfills_rig_options_from_annotation() {
    let root = write_fixture();
    let message = apply_annotation_to_manifest(
      root.to_string_lossy().to_string(),
      "live2d_x".to_string(),
    )
    .expect("apply");
    assert!(message.contains("headPivot"));

    let manifest_path = root
      .join("live2d")
      .join("live2d_x")
      .join("source")
      .join("rig")
      .join("manifest.json");
    let text = fs::read_to_string(&manifest_path).expect("read manifest");
    let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
    let options = value.get("rigOptions").expect("rigOptions");
    assert_eq!(options["headPivot"], serde_json::json!([50, 40]));
    assert_eq!(options["mouthPivot"], serde_json::json!([50, 60]));
    assert_eq!(options["eyeCenters"]["l"], serde_json::json!([60, 45]));
    assert_eq!(options["eyeCenters"]["r"], serde_json::json!([40, 45]));
    // gazeCenter 取双眼中点
    assert_eq!(options["gazeCenter"], serde_json::json!([50, 45]));

    let _ = fs::remove_dir_all(&root);
  }

  #[test]
  fn reports_missing_annotation_without_touching_manifest() {
    let root = std::env::temp_dir().join(format!("catlib-anno-miss-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let rig = root.join("live2d").join("live2d_y").join("source").join("rig");
    fs::create_dir_all(&rig).expect("rig");
    fs::write(rig.join("manifest.json"), r#"{"rigOptions":{}}"#).expect("manifest");

    let error = apply_annotation_to_manifest(
      root.to_string_lossy().to_string(),
      "live2d_y".to_string(),
    )
    .expect_err("should fail");
    assert!(error.contains("还没有标注数据"));
    let text = fs::read_to_string(rig.join("manifest.json")).expect("read");
    assert_eq!(text, r#"{"rigOptions":{}}"#);

    let _ = fs::remove_dir_all(&root);
  }
}

/* ---------------- Live2D 图层比对（PS 式） ---------------- */

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LayerEntry {
  id: String,
  role: String,
  group: String,
  file: String,
  path: String,
  offset: [i64; 2],
  hidden: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LayerManifest {
  canvas_w: i64,
  canvas_h: i64,
  layers: Vec<LayerEntry>,
}

/// 读取 rig manifest 里的图层，并合并 data/layers.json 里保存的顺序/偏移/隐藏状态
#[tauri::command]
fn load_live2d_layers(resource_root: String, group_id: String) -> Result<LayerManifest, String> {
  let root = PathBuf::from(&resource_root);
  let group_dir = root.join("live2d").join(sanitize_file_name(&group_id));
  let rig_dir = group_dir.join("source").join("rig");
  let manifest_path = rig_dir.join("manifest.json");
  let text = fs::read_to_string(&manifest_path).map_err(|_| "找不到 rig manifest".to_string())?;
  let manifest: serde_json::Value =
    serde_json::from_str(&text).map_err(|error| error.to_string())?;

  let canvas_w = manifest
    .get("canvas")
    .and_then(|value| value.get("w"))
    .and_then(|value| value.as_i64())
    .unwrap_or(1280);
  let canvas_h = manifest
    .get("canvas")
    .and_then(|value| value.get("h"))
    .and_then(|value| value.as_i64())
    .unwrap_or(1280);

  // 已保存的状态：order / offsets / hidden
  let state_path = group_dir.join("data").join("layers.json");
  let state: serde_json::Value = fs::read_to_string(&state_path)
    .ok()
    .and_then(|raw| serde_json::from_str(&raw).ok())
    .unwrap_or(serde_json::Value::Null);

  let order: Vec<String> = state
    .get("order")
    .and_then(|value| value.as_array())
    .map(|list| list.iter().filter_map(|item| item.as_str().map(str::to_string)).collect())
    .unwrap_or_default();
  let hidden: Vec<String> = state
    .get("hidden")
    .and_then(|value| value.as_array())
    .map(|list| list.iter().filter_map(|item| item.as_str().map(str::to_string)).collect())
    .unwrap_or_default();

  let mut layers: Vec<LayerEntry> = Vec::new();
  if let Some(list) = manifest.get("layers").and_then(|value| value.as_array()) {
    for (index, layer) in list.iter().enumerate() {
      let id = layer
        .get("id")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("layer{index}"));
      let file = layer
        .get("file")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
      let path = rig_dir.join(&file);
      if !path.is_file() {
        continue;
      }
      let offset = state
        .get("offsets")
        .and_then(|value| value.get(&id))
        .and_then(|value| value.as_array())
        .map(|pair| {
          [
            pair.first().and_then(|item| item.as_i64()).unwrap_or(0),
            pair.get(1).and_then(|item| item.as_i64()).unwrap_or(0),
          ]
        })
        .unwrap_or_else(|| {
          let from_manifest = layer.get("offset").and_then(|value| value.as_array());
          match from_manifest {
            Some(pair) => [
              pair.first().and_then(|item| item.as_i64()).unwrap_or(0),
              pair.get(1).and_then(|item| item.as_i64()).unwrap_or(0),
            ],
            None => [0, 0],
          }
        });

      layers.push(LayerEntry {
        hidden: hidden.iter().any(|value| value == &id),
        id,
        role: layer
          .get("role")
          .and_then(|value| value.as_str())
          .unwrap_or_default()
          .to_string(),
        group: layer
          .get("group")
          .and_then(|value| value.as_str())
          .unwrap_or_default()
          .to_string(),
        file,
        path: path_to_string(path),
        offset,
      });
    }
  }

  // 按保存过的顺序排；没记录的排在后面保持原序
  layers.sort_by_key(|layer| {
    order
      .iter()
      .position(|id| id == &layer.id)
      .unwrap_or(usize::MAX)
  });

  Ok(LayerManifest { canvas_w, canvas_h, layers })
}

/// 保存图层顺序 / 偏移 / 隐藏状态
#[tauri::command]
fn save_live2d_layers(
  resource_root: String,
  group_id: String,
  payload: serde_json::Value,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let dir = root
    .join("live2d")
    .join(sanitize_file_name(&group_id))
    .join("data");
  fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
  let content = serde_json::to_string_pretty(&payload).map_err(|error| error.to_string())?;
  let target = dir.join("layers.json");
  let temp = dir.join("layers.json.tmp");
  fs::write(&temp, content).map_err(|error| error.to_string())?;
  fs::rename(&temp, &target).map_err(|error| error.to_string())?;
  Ok(())
}

/* ---------------- Live2D 遮挡计算（后端做，避免 canvas 跨源读像素） ---------------- */

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayerState {
  id: String,
  file: String,
  #[serde(default)]
  offset: [i64; 2],
  #[serde(default)]
  hidden: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OcclusionResult {
  /// 被上层遮住的像素占比
  ratio: f64,
  /// 选中层内容的包围盒 [x, y, w, h]（没有内容时为 null）
  bbox: Option<[i64; 4]>,
  /// 红色遮罩 PNG 的 data URL（没有遮挡时为空串）
  mask_data_url: String,
}

/// 计算某一层被它上面各层遮住的范围
#[tauri::command]
fn compute_live2d_occlusion(
  resource_root: String,
  group_id: String,
  selected_id: String,
  layers: Vec<LayerState>,
) -> Result<OcclusionResult, String> {
  let root = PathBuf::from(&resource_root);
  let rig_dir = root
    .join("live2d")
    .join(sanitize_file_name(&group_id))
    .join("source")
    .join("rig");

  let manifest_path = rig_dir.join("manifest.json");
  let manifest_text = fs::read_to_string(&manifest_path).map_err(|_| "找不到 rig manifest".to_string())?;
  let manifest: serde_json::Value =
    serde_json::from_str(&manifest_text).map_err(|error| error.to_string())?;
  let width = manifest
    .get("canvas")
    .and_then(|value| value.get("w"))
    .and_then(|value| value.as_i64())
    .unwrap_or(1280)
    .max(1) as u32;
  let height = manifest
    .get("canvas")
    .and_then(|value| value.get("h"))
    .and_then(|value| value.as_i64())
    .unwrap_or(1280)
    .max(1) as u32;

  // 计算用缩小副本，长边不超过 900，速度更快且肉眼判断足够
  let scale = (900.0 / width.max(height) as f64).min(1.0);
  let w = ((width as f64 * scale).round() as u32).max(1);
  let h = ((height as f64 * scale).round() as u32).max(1);
  let cell_count = (w as usize) * (h as usize);

  let mut selected_mask = vec![false; cell_count];
  let mut above_mask = vec![false; cell_count];
  let mut has_selected = false;
  let mut found = false;

  for (index, layer) in layers.iter().enumerate() {
    let is_selected = layer.id == selected_id;
    let is_above = !is_selected && index > layers.iter().position(|item| item.id == selected_id).unwrap_or(usize::MAX);
    if !is_selected && !is_above {
      continue;
    }
    if layer.hidden {
      continue;
    }
    let path = rig_dir.join(&layer.file);
    let Ok(image) = image::open(&path) else { continue };
    let rgba = image.to_rgba8();
    let (iw, ih) = rgba.dimensions();
    let ox = (layer.offset[0] as f64 * scale).round() as i64;
    let oy = (layer.offset[1] as f64 * scale).round() as i64;

    for y in 0..ih {
      let target_y = y as i64 + oy;
      if target_y < 0 || target_y >= h as i64 {
        continue;
      }
      for x in 0..iw {
        let target_x = x as i64 + ox;
        if target_x < 0 || target_x >= w as i64 {
          continue;
        }
        let alpha = rgba.get_pixel(x, y)[3];
        if alpha <= 8 {
          continue;
        }
        let cell = (target_y as usize) * (w as usize) + (target_x as usize);
        if is_selected {
          selected_mask[cell] = true;
          has_selected = true;
        } else {
          above_mask[cell] = true;
        }
      }
    }
    if is_selected {
      found = true;
    }
  }

  if !found || !has_selected {
    return Ok(OcclusionResult { ratio: 0.0, bbox: None, mask_data_url: String::new() });
  }

  let mut visible = 0usize;
  let mut occluded = 0usize;
  let mut min_x = w as i64;
  let mut min_y = h as i64;
  let mut max_x = -1i64;
  let mut max_y = -1i64;
  let mut mask_pixels: Vec<u8> = vec![0; cell_count * 4];

  for y in 0..h as usize {
    for x in 0..w as usize {
      let cell = y * (w as usize) + x;
      if !selected_mask[cell] {
        continue;
      }
      visible += 1;
      if x < min_x as usize {
        min_x = x as i64;
      }
      if (x as i64) > max_x {
        max_x = x as i64;
      }
      if y < min_y as usize {
        min_y = y as i64;
      }
      if (y as i64) > max_y {
        max_y = y as i64;
      }
      if above_mask[cell] {
        occluded += 1;
        let index = cell * 4;
        mask_pixels[index] = 255;
        mask_pixels[index + 1] = 64;
        mask_pixels[index + 2] = 90;
        mask_pixels[index + 3] = 200;
      }
    }
  }

  let bbox = if max_x >= min_x {
    let invert = 1.0 / scale;
    Some([
      (min_x as f64 * invert).round() as i64,
      (min_y as f64 * invert).round() as i64,
      ((max_x - min_x + 1) as f64 * invert).round() as i64,
      ((max_y - min_y + 1) as f64 * invert).round() as i64,
    ])
  } else {
    None
  };

  let ratio = if visible > 0 { occluded as f64 / visible as f64 } else { 0.0 };
  if occluded == 0 {
    return Ok(OcclusionResult { ratio, bbox, mask_data_url: String::new() });
  }

  // 把遮罩编码成 PNG，直接给前端当图片叠上去（不需要读像素）
  let buffer = image::RgbaImage::from_raw(w, h, mask_pixels).ok_or("遮罩生成失败".to_string())?;
  let mut cursor = std::io::Cursor::new(Vec::new());
  image::DynamicImage::ImageRgba8(buffer)
    .write_to(&mut cursor, image::ImageFormat::Png)
    .map_err(|error| error.to_string())?;
  let encoded = cursor.into_inner();
  Ok(OcclusionResult {
    ratio,
    bbox,
    mask_data_url: format!("data:image/png;base64,{}", encode_base64(&encoded)),
  })
}

/// 重命名单个条目（只改 metadata 里的标题，不动文件夹名）
#[tauri::command]
fn rename_library_item(
  app: AppHandle,
  resource_root: String,
  category: String,
  item_id: String,
  title: String,
) -> Result<(), String> {
  let root = PathBuf::from(&resource_root);
  let mut metadata = load_library_metadata(&app, &root)?;
  let entry = metadata
    .entry(format!("{category}/{item_id}"))
    .or_default();
  let trimmed = title.trim();
  entry.title = if trimmed.is_empty() {
    None
  } else {
    Some(trimmed.to_string())
  };
  write_library_metadata(&app, &root, &metadata)
}

#[cfg(test)]
mod novel_ingest_tests {
  use super::*;

  #[test]
  fn moves_cover_and_parses_intro() {
    let root = std::env::temp_dir().join(format!("catlib-novel-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let group = root.join("novels").join("novel_9");
    let source = group.join("source");
    fs::create_dir_all(&source).expect("source dir");
    fs::write(source.join("封面.jpg"), vec![9u8; 32]).expect("cover");
    fs::write(source.join("book.txt"), "正文".as_bytes()).expect("txt");
    fs::write(
      source.join("简介.json"),
      r#"{"title":"测试书","author":"张三","category":"科幻","status":"连载","intro":"一句话简介"}"#,
    )
    .expect("intro");

    let (title, summary, tags) = ingest_novel_extras(&group, &source).expect("ingest");

    assert_eq!(title.as_deref(), Some("测试书"));
    let summary = summary.expect("summary");
    assert!(summary.contains("张三"));
    assert!(summary.contains("一句话简介"));
    let tags = tags.expect("tags");
    assert!(tags.iter().any(|tag| tag == "小说"));
    assert!(tags.iter().any(|tag| tag == "张三"));

    // 封面已经挪到 cover/，正文与简介留在 source/
    assert!(group.join("cover").join("cover.jpg").is_file());
    assert!(!source.join("封面.jpg").exists());
    assert!(source.join("book.txt").is_file());
    assert!(source.join("简介.json").is_file());

    let _ = fs::remove_dir_all(&root);
  }

  #[test]
  fn tolerates_missing_extras() {
    let root = std::env::temp_dir().join(format!("catlib-novel-plain-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let group = root.join("novels").join("novel_8");
    let source = group.join("source");
    fs::create_dir_all(&source).expect("source dir");
    fs::write(source.join("book.txt"), "正文".as_bytes()).expect("txt");

    let (title, summary, tags) = ingest_novel_extras(&group, &source).expect("ingest");
    assert!(title.is_none());
    assert!(summary.is_none());
    assert!(tags.is_none());

    let _ = fs::remove_dir_all(&root);
  }
}

#[cfg(test)]
mod novel_parse_tests {
  use super::*;

  /// 用「不压缩」方式拼一个 zip（epub 本质也是 zip），避免依赖压缩特性
  fn build_archive(path: &Path, entries: &[(&str, &[u8])]) {
    let file = fs::File::create(path).expect("create archive");
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
      .compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in entries {
      writer.start_file(*name, options).expect("start file");
      writer.write_all(bytes).expect("write entry");
    }
    writer.finish().expect("finish");
  }

  fn test_root(tag: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
      .join("target")
      .join("novel-parse-tests")
      .join(tag)
  }

  #[test]
  fn extracts_epub_text_in_spine_order() {
    let root = test_root("epub");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("root dir");
    let path = root.join("book.epub");
    build_archive(
      &path,
      &[
        (
          "META-INF/container.xml",
          br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        ),
        (
          "OEBPS/content.opf",
          br#"<package><manifest><item href="Text/a.xhtml" id="a.xhtml"/><item href="Text/b.xhtml" id="b.xhtml"/></manifest><spine><itemref idref="b.xhtml"/><itemref idref="a.xhtml"/></spine></package>"#,
        ),
        (
          "OEBPS/Text/a.xhtml",
          "<html><body><h1>第一章 起点</h1><p>你好&amp;世界</p></body></html>".as_bytes(),
        ),
        (
          "OEBPS/Text/b.xhtml",
          b"<html><body><p>BBB</p><script>var x = 1;</script></body></html>",
        ),
      ],
    );

    let text = read_epub_text(&path).expect("epub text");
    // spine 里 b 排在 a 前面，所以 BBB 应在「第一章」之前
    let first = text.find("BBB").expect("has BBB");
    let second = text.find("第一章").expect("has chapter");
    assert!(first < second, "text={text}");
    assert!(text.contains("你好&世界"), "text={text}");
    assert!(!text.contains("var x"), "script 应被丢弃：{text}");

    let _ = fs::remove_dir_all(&root);
  }

  #[test]
  fn extracts_text_from_zip_naturally_sorted() {
    let root = test_root("zip");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("root dir");
    let path = root.join("book.zip");
    build_archive(
      &path,
      &[
        ("10.txt", "第十章".as_bytes()),
        ("2.txt", "第二章".as_bytes()),
        ("cover.jpg", &[1u8, 2, 3]),
      ],
    );

    let text = read_zip_text(&path).expect("zip text");
    let second = text.find("第二章").expect("has 2");
    let tenth = text.find("第十章").expect("has 10");
    // 自然排序：2 在 10 前面
    assert!(second < tenth, "text={text}");

    let _ = fs::remove_dir_all(&root);
  }
}
