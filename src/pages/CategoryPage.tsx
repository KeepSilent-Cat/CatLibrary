const rememberedSorts = new Map<string,import("@/data/library").SortMode>();
const rememberedPages = new Map<string,number>();
import {
  ChevronLeft,
  ChevronRight,
  ChevronsLeft,
  ChevronsRight,
  Eye,
  EyeOff,
  FolderPlus,
  ListChecks,
  Loader2,
  Maximize2,
  Minimize2,
  MousePointer2,
  MousePointerClick,
  Plus,
  RotateCcw,
  Tag,
  Volume2,
  VolumeX,
  X,
} from "lucide-react";
import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import AddItemsModal from "@/components/AddItemsModal";
import ComicSearchBox from "@/components/ComicSearchBox";
import EditableNumber from "@/components/EditableNumber";
import LibraryCard from "@/components/LibraryCard";
import TagFilterControl from "@/components/TagFilterControl";
import ImageCoverPicker from "@/components/ImageCoverPicker";
import {
  categoryMeta,
  type CategoryKey,
  type LibraryItem,
  type SortMode,
  type VideoSoundMode,
} from "@/data/library";
import { loadLibraryIndex, clearLibraryIndexCache, filterLibraryIndex } from "@/lib/library-source";
import { cn } from "@/lib/utils";
import { useAppStore } from "@/store/useAppStore";

const EMPTY_TAGS: string[] = [];

// 生成翻页数字：当前页附近的 5 页（当前页尽量居中），边界裁剪
function getPageNumbers(current: number, total: number): number[] {
  if (total <= 7) {
    return Array.from({ length: total }, (_, index) => index);
  }
  let start = Math.max(0, current - 2);
  let end = Math.min(total - 1, current + 2);
  if (end - start < 4) {
    if (start === 0) {
      end = Math.min(total - 1, 4);
    } else {
      start = Math.max(0, total - 5);
    }
  }
  const pages: number[] = [];
  for (let index = start; index <= end; index += 1) {
    pages.push(index);
  }
  return pages;
}

function PageNav({
  current,
  total,
  onGoto,
}: {
  current: number;
  total: number;
  onGoto: (page: number) => void;
}) {
  const [jump, setJump] = useState("");
  const pages = getPageNumbers(current, total);
  const navBtn =
    "inline-flex h-7 min-w-7 items-center justify-center rounded-full border border-white/16 bg-white/8 px-1.5 text-xs text-white/70 transition hover:bg-white/16 disabled:cursor-not-allowed disabled:opacity-35";
  const activeBtn =
    "inline-flex h-7 min-w-7 items-center justify-center rounded-full border border-sky-300/50 bg-sky-300/22 px-1.5 text-xs font-semibold text-sky-100";
  return (
    <div className="flex items-center gap-1">
      <button type="button" onClick={() => onGoto(0)} disabled={current <= 0} title="第一页" className={navBtn}>
        <ChevronsLeft className="h-3.5 w-3.5" />
      </button>
      <button type="button" onClick={() => onGoto(current - 1)} disabled={current <= 0} title="上一页" className={navBtn}>
        <ChevronLeft className="h-3.5 w-3.5" />
      </button>
      {pages.map((page) => (
        <button
          key={page}
          type="button"
          onClick={() => onGoto(page)}
          className={page === current ? activeBtn : navBtn}
        >
          {page + 1}
        </button>
      ))}
      <button type="button" onClick={() => onGoto(current + 1)} disabled={current >= total - 1} title="下一页" className={navBtn}>
        <ChevronRight className="h-3.5 w-3.5" />
      </button>
      <button type="button" onClick={() => onGoto(total - 1)} disabled={current >= total - 1} title="最后一页" className={navBtn}>
        <ChevronsRight className="h-3.5 w-3.5" />
      </button>
      <input
        value={jump}
        onChange={(event) => setJump(event.target.value.replace(/[^0-9]/g, ""))}
        onKeyDown={(event) => {
          if (event.key === "Enter") {
            const target = Number(jump);
            if (Number.isFinite(target) && target >= 1 && target <= total) {
              onGoto(target - 1);
              setJump("");
            }
          }
        }}
        placeholder="页"
        title="跳转到第几页（回车确认）"
        className="h-7 w-12 rounded-full border border-white/16 bg-white/8 px-2 text-center text-xs text-white outline-none placeholder:text-white/35 focus:border-white/36"
      />
    </div>
  );
}

const sortOptions: Array<{ value: SortMode; label: string }> = [
  { value: "default", label: "标准排序" },
  { value: "time_desc", label: "按时间" },
  { value: "name_asc", label: "按名称" },
];

// 非视频分类使用 aspect-[5/6]，高 = 宽 × 6/5；视频分类宽高可独立调节；间距 gap-4 = 16px
const GRID_GAP = 16;
const CARD_MIN_WIDTH = 200;
const CARD_ASPECT = 6 / 5;
const VIDEO_CARD_WIDTH_MIN = 100;
const VIDEO_CARD_WIDTH_MAX = 1500;
const VIDEO_CARD_HEIGHT_MIN = 100;
const VIDEO_CARD_HEIGHT_MAX = 1200;
const VIDEO_PAGE_SIZE_MIN = 2;
const VIDEO_PAGE_SIZE_MAX = 50;

const FALLBACK_LAYOUT = { cols: 5, rows: 2, pageSize: 10, cardWidth: 200, cardHeight: 240 };

function naturalCompare(left: string, right: string) {
  return left.localeCompare(right, undefined, {
    numeric: true,
    sensitivity: "base",
  });
}

function sortLibraryItems(items: LibraryItem[], sortMode: SortMode) {
  const cloned = [...items];

  switch (sortMode) {
    case "time_desc":
      return cloned.sort((left, right) => right.modifiedAt - left.modifiedAt || naturalCompare(left.id, right.id));
    case "name_asc":
      return cloned.sort((left, right) => naturalCompare(left.title, right.title));
    case "default":
    default:
      return cloned.sort((left, right) => naturalCompare(left.id, right.id));
  }
}

// 卡片宽/高调节（滑块 + 可点击输入），普通模式与全屏模式共用
function CardSizeControl({
  label,
  value,
  min,
  max,
  suffix,
  onChange,
}: {
  label: string;
  value: number;
  min: number;
  max: number;
  suffix: string;
  onChange: (value: number) => void;
}) {
  return (
    <label className="flex items-center gap-2.5 text-xs text-white/72">
      <span className="whitespace-nowrap">{label}</span>
      <input
        type="range"
        min={min}
        max={max}
        step={10}
        value={value}
        onChange={(event) => onChange(Number(event.target.value))}
        className="h-1.5 w-24 cursor-pointer accent-sky-300"
      />
      <EditableNumber value={value} min={min} max={max} suffix={suffix} onChange={onChange} />
    </label>
  );
}

// 每页数量调节（滑块 + 可点击输入 + 自动）
function PageSizeControl({
  value,
  onChange,
}: {
  value: number;
  onChange: (value: number) => void;
}) {
  return (
    <label className="flex items-center gap-2.5 text-xs text-white/72">
      <span className="whitespace-nowrap">每页数量</span>
      <input
        type="range"
        min={VIDEO_PAGE_SIZE_MIN}
        max={VIDEO_PAGE_SIZE_MAX}
        step={1}
        value={Math.min(value, VIDEO_PAGE_SIZE_MAX)}
        onChange={(event) => onChange(Number(event.target.value))}
        className="h-1.5 w-24 cursor-pointer accent-sky-300"
      />
      <EditableNumber
        value={value}
        min={VIDEO_PAGE_SIZE_MIN}
        max={VIDEO_PAGE_SIZE_MAX}
        suffix=" 项"
        onChange={onChange}
      />
      <button
        type="button"
        onClick={() => onChange(0)}
        title="恢复为按一屏自动计算"
        className="inline-flex items-center gap-1 rounded-full border border-white/16 bg-white/8 px-2.5 py-1 text-xs text-white/76 transition hover:bg-white/16"
      >
        <RotateCcw className="h-3 w-3" />
        自动
      </button>
    </label>
  );
}

// 统一进度条（视频页底部控制台，普通模式与全屏模式共用）
function VideoProgressControl({
  videoProgress,
  onProgressChange,
}: {
  videoProgress: number;
  onProgressChange: (value: number) => void;
}) {
  return (
    <>
      <span className="whitespace-nowrap text-xs text-white/62">统一进度</span>
      <input
        type="range"
        min={0}
        max={1000}
        step={1}
        value={Math.round(videoProgress * 1000)}
        onChange={(event) => onProgressChange(Number(event.target.value) / 1000)}
        className="h-1.5 min-w-40 flex-1 cursor-pointer accent-sky-300"
      />
      <span className="w-12 text-right text-xs tabular-nums text-white/76">
        {Math.round(videoProgress * 100)}%
      </span>
    </>
  );
}

// 声音控制（静音 + 三种出声模式），普通模式与全屏模式共用
function SoundModeControl({
  videoMuted,
  onToggleMuted,
  videoSoundMode,
  onSoundModeChange,
}: {
  videoMuted: boolean;
  onToggleMuted: () => void;
  videoSoundMode: VideoSoundMode;
  onSoundModeChange: (mode: VideoSoundMode) => void;
}) {
  return (
    <>
      <button
        type="button"
        onClick={onToggleMuted}
        title={videoMuted ? "开启声音" : "静音"}
        className="inline-flex items-center gap-1.5 rounded-full border border-white/16 bg-white/8 px-3 py-1.5 text-xs text-white/82 transition hover:bg-white/16"
      >
        {videoMuted ? <VolumeX className="h-3.5 w-3.5" /> : <Volume2 className="h-3.5 w-3.5" />}
        {videoMuted ? "已静音" : "有声"}
      </button>

      <div className="flex items-center gap-1 rounded-full border border-white/16 bg-white/8 p-1">
        <button
          type="button"
          onClick={() => onSoundModeChange("all")}
          className={`inline-flex items-center gap-1.5 rounded-full px-3 py-1 text-xs transition ${
            videoSoundMode === "all"
              ? "bg-sky-300/22 text-sky-100"
              : "text-white/62 hover:text-white/88"
          }`}
        >
          <Volume2 className="h-3.5 w-3.5" />
          全部出声
        </button>
        <button
          type="button"
          onClick={() => onSoundModeChange("hover")}
          className={`inline-flex items-center gap-1.5 rounded-full px-3 py-1 text-xs transition ${
            videoSoundMode === "hover"
              ? "bg-sky-300/22 text-sky-100"
              : "text-white/62 hover:text-white/88"
          }`}
        >
          <MousePointer2 className="h-3.5 w-3.5" />
          仅悬浮
        </button>
        <button
          type="button"
          onClick={() => onSoundModeChange("selected")}
          className={`inline-flex items-center gap-1.5 rounded-full px-3 py-1 text-xs transition ${
            videoSoundMode === "selected"
              ? "bg-sky-300/22 text-sky-100"
              : "text-white/62 hover:text-white/88"
          }`}
        >
          <MousePointerClick className="h-3.5 w-3.5" />
          选中出声
        </button>
      </div>

      {videoSoundMode === "selected" ? (
        <span className="whitespace-nowrap text-[10px] text-white/42">点击卡片多选出声 · 双击打开</span>
      ) : null}
    </>
  );
}

export default function CategoryPage({
  category,
  favoritesOnly = false,
  hideHeader = false,
}: {
  category: CategoryKey;
  favoritesOnly?: boolean;
  hideHeader?: boolean;
}) {
  const navigate = useNavigate();
  const meta = categoryMeta.find((item) => item.key === category)!;
  const resourceRoot = useAppStore((state) => state.resourceRoot);
  const previewMode = useAppStore((state) => state.previewMode);
  const imagePreviewBehavior = useAppStore((state) => state.imagePreviewBehavior);
  const videoPreviewBehavior = useAppStore((state) => state.videoPreviewBehavior);
  const videoCardWidth = useAppStore((state) => state.videoCardWidth);
  const videoCardHeight = useAppStore((state) => state.videoCardHeight);
  const videoPageSize = useAppStore((state) => state.videoPageSize);
  const videoAutoLayout = useAppStore((state) => state.videoAutoLayout);
  const videoShowInfo = useAppStore((state) => state.videoShowInfo);
  const videoMuted = useAppStore((state) => state.videoMuted);
  const videoSoundMode = useAppStore((state) => state.videoSoundMode);
  const videoFitMode = useAppStore((state) => state.videoFitMode);
  const videoProgress = useAppStore((state) => state.videoProgress);
  const favoriteIds = useAppStore((state) => state.favoriteIds);
  const setVideoCardWidth = useAppStore((state) => state.setVideoCardWidth);
  const setVideoCardHeight = useAppStore((state) => state.setVideoCardHeight);
  const setVideoPageSize = useAppStore((state) => state.setVideoPageSize);
  const setVideoAutoLayout = useAppStore((state) => state.setVideoAutoLayout);
  const setVideoShowInfo = useAppStore((state) => state.setVideoShowInfo);
  const setVideoMuted = useAppStore((state) => state.setVideoMuted);
  const setVideoSoundMode = useAppStore((state) => state.setVideoSoundMode);
  const setVideoFitMode = useAppStore((state) => state.setVideoFitMode);
  const setVideoProgress = useAppStore((state) => state.setVideoProgress);
  const toggleFavorite = useAppStore((state) => state.toggleFavorite);
  const setSavedToast = useAppStore((state) => state.setSavedToast);
  const [items, setItems] = useState<LibraryItem[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  // 记录已成功加载过的「分类 + 根目录」标识；同一标识下的再次加载（改分级/重命名/删除后的刷新）
  // 属于静默刷新，就地更新卡片，不再整块切到加载态，避免肉眼可见的闪烁。
  const loadedIdentityRef = useRef<string | null>(null);
  const viewKey=resourceRoot+"/"+category+"/"+favoritesOnly;
  const [sortMode, setSortMode] = useState<SortMode>(()=>rememberedSorts.get(viewKey)??"default");
  useEffect(()=>{rememberedSorts.set(viewKey,sortMode);},[viewKey,sortMode]);
  const isVideoCategory = category === "videos";

  const gridAreaRef = useRef<HTMLDivElement | null>(null);
  const [gridSize, setGridSize] = useState({ width: 0, height: 0 });
  const pageKey = viewKey;
  const [page, setPage] = useState(()=>rememberedPages.get(pageKey)??0);
  useEffect(()=>{rememberedPages.set(pageKey,page);},[pageKey,page]);

  const [refreshKey, setRefreshKey] = useState(0);
  const [addModalOpen, setAddModalOpen] = useState(false);
  const [creatingGame, setCreatingGame] = useState(false);
  const [creatingLive2d, setCreatingLive2d] = useState(false);
  // 添加完成后跳到最后一项所在页
  const jumpToNewestRef = useRef(false);

  // 全屏浏览：只显示卡片网格，顶部/底部控制台随鼠标移动显隐
  const [fullscreen, setFullscreen] = useState(false);
  const [controlsVisible, setControlsVisible] = useState(true);
  const idleTimerRef = useRef<number | null>(null);
  const lastMoveRef = useRef({ x: -1, y: -1 });
  const pokeControls = useCallback(() => {
    setControlsVisible(true);
    if (idleTimerRef.current !== null) {
      window.clearTimeout(idleTimerRef.current);
    }
    idleTimerRef.current = window.setTimeout(() => setControlsVisible(false), 2500);
  }, []);

  // 全屏时窗口级监听：鼠标移动（位移超过 4px 才算，防手抖）、按键、点击、滚轮都让控制台出现
  useEffect(() => {
    if (!fullscreen) {
      return;
    }

    const handleMove = (event: MouseEvent) => {
      const last = lastMoveRef.current;
      if (Math.abs(event.clientX - last.x) + Math.abs(event.clientY - last.y) > 4) {
        lastMoveRef.current = { x: event.clientX, y: event.clientY };
        pokeControls();
      }
    };
    const handleActivity = () => pokeControls();

    window.addEventListener("mousemove", handleMove);
    window.addEventListener("keydown", handleActivity);
    window.addEventListener("click", handleActivity);
    window.addEventListener("wheel", handleActivity);
    pokeControls();

    return () => {
      window.removeEventListener("mousemove", handleMove);
      window.removeEventListener("keydown", handleActivity);
      window.removeEventListener("click", handleActivity);
      window.removeEventListener("wheel", handleActivity);
      if (idleTimerRef.current !== null) {
        window.clearTimeout(idleTimerRef.current);
      }
    };
  }, [fullscreen, pokeControls]);

  // 选中出声模式：记录选中的卡片（支持多选，点选切换）
  const [selectedVideoIds, setSelectedVideoIds] = useState<string[]>([]);
  useEffect(() => {
    setSelectedVideoIds([]);
  }, [category]);

  const selectedModeActive = isVideoCategory && videoSoundMode === "selected";

  useEffect(() => {
    let cancelled = false;

    // 分类/根目录变化时才算“换场景”，需要显示加载态；刷新键变化属于静默刷新，保留旧列表。
    const identity = `${resourceRoot}::${category}`;
    if (loadedIdentityRef.current !== identity) {
      setLoading(true);
    }
    setError(null);

    loadLibraryIndex(resourceRoot)
      .then((index) => {
        if (!cancelled) {
          setItems(index[category]);
        }
      })
      .catch((currentError) => {
        if (!cancelled) {
          setError(currentError instanceof Error ? currentError.message : "读取素材目录失败");
          setItems([]);
        }
      })
      .finally(() => {
        if (!cancelled) {
          loadedIdentityRef.current = identity;
          setLoading(false);
        }
      });

    return () => {
      cancelled = true;
    };
  }, [category, resourceRoot, refreshKey]);

  // 测量网格区域尺寸，按实际可用空间自适应列数与行数，保证每页内容一屏放得下
  // 注意：网格在数据加载完成后才渲染，effect 依赖里必须包含加载状态，否则 observer 永远挂不上
  useEffect(() => {
    const element = gridAreaRef.current;
    if (!element) {
      return;
    }

    // 窗口放大/全屏时 ResizeObserver 会连续触发几十次，若每次都立刻重算布局，
    // 会引发整页卡片反复重排 + 重挂图片。这里做防抖，等尺寸稳定后再算一次。
    let timer = 0;
    const applySize = () => {
      const rect = element.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) {
        return;
      }
      const width = Math.round(rect.width);
      const height = Math.round(rect.height);
      setGridSize((current) =>
        current.width === width && current.height === height ? current : { width, height },
      );
    };

    applySize();

    const observer = new ResizeObserver(() => {
      window.clearTimeout(timer);
      timer = window.setTimeout(applySize, 120);
    });

    observer.observe(element);
    return () => {
      window.clearTimeout(timer);
      observer.disconnect();
    };
  }, [loading, error, items.length, category, resourceRoot, fullscreen]);

  // 阻止 WebView2 对拖入文件的默认导航行为
  useEffect(() => {
    const preventDefault = (event: DragEvent) => event.preventDefault();
    window.addEventListener("dragover", preventDefault);
    window.addEventListener("drop", preventDefault);
    return () => {
      window.removeEventListener("dragover", preventDefault);
      window.removeEventListener("drop", preventDefault);
    };
  }, []);

  const ratingFilter = useAppStore((state) => state.ratingFilter);
  const tagFilterRaw = useAppStore((state) => state.tagFilters[category] as string[] | undefined);
  const tagFilter = tagFilterRaw ?? EMPTY_TAGS;
  const cardInfoMode = useAppStore((state) => state.cardInfoMode);
  const setCardInfoMode = useAppStore((state) => state.setCardInfoMode);
  const toggleTagFilter = useAppStore((state) => state.toggleTagFilter);
  const clearTagFilter = useAppStore((state) => state.clearTagFilter);

  // 批量整理
  const [batchMode, setBatchMode] = useState(false);
  const [batchSelection, setBatchSelection] = useState<string[]>([]);
  const [batchBusy, setBatchBusy] = useState(false);
  const [batchTagInput, setBatchTagInput] = useState("");
  const [batchConfirmDelete, setBatchConfirmDelete] = useState(false);
  // 卡片右键菜单
  const [cardMenu, setCardMenu] = useState<{ x: number; y: number; item: LibraryItem } | null>(null);
  const [menuConfirmDelete, setMenuConfirmDelete] = useState(false);
  const [renameTarget, setRenameTarget] = useState<LibraryItem | null>(null);
  const [renameValue, setRenameValue] = useState("");
  const [menuBusy, setMenuBusy] = useState(false);
  const [batchCoverOpen, setBatchCoverOpen] = useState(false);
  const [batchCoverLoading, setBatchCoverLoading] = useState(false);
  const [batchCoverItems, setBatchCoverItems] = useState<LibraryItem[]>([]);

  // 标签筛选条的候选标签：与内容共用同一套分级隐藏规则——
  // 被当前显示范围排除的素材，其独有的标签也不参与筛选（全年龄模式下不会冒出 18+ 专属标签）
  const allTags = useMemo(() => {
    const set = new Set<string>();
    for (const item of items) {
      if (item.rating > ratingFilter) {
        continue;
      }
      for (const tag of item.tags) {
        set.add(tag);
      }
    }
    return [...set].sort((left, right) => left.localeCompare(right, "zh-Hans-CN"));
  }, [items, ratingFilter]);

  const sortedItems = useMemo(() => {
    // 按内容分级过滤：0=仅全年龄 1=含擦边R15 2=全部
    // 标签筛选：需同时包含全部选中标签（AND）
    const filtered = items.filter(
      (item) =>
        item.rating <= ratingFilter &&
        (tagFilter.length === 0 || tagFilter.every((tag) => item.tags.includes(tag))),
    );
    return sortLibraryItems(filtered, sortMode);
  }, [items, sortMode, ratingFilter, tagFilter]);

  // 收藏模式：只保留当前分类下已收藏的条目
  const visibleItems = useMemo(() => {
    if (!favoritesOnly) {
      return sortedItems;
    }

    return sortedItems.filter((item) => favoriteIds.includes(`${category}/${item.id}`));
  }, [sortedItems, favoritesOnly, category, favoriteIds]);

  /* ---------- 批量整理 ---------- */
  const exitBatchMode = () => {
    setBatchMode(false);
    setBatchSelection([]);
    setBatchTagInput("");
    setBatchConfirmDelete(false);
  };

  const toggleBatchItem = (id: string) => {
    setBatchSelection((previous) =>
      previous.includes(id) ? previous.filter((existing) => existing !== id) : [...previous, id],
    );
  };

  const refreshAfterBatch = () => {
    clearLibraryIndexCache(resourceRoot);
    setRefreshKey((key) => key + 1);
  };

  /* ---------- 卡片右键操作 ---------- */
  const openCardMenu = (event: React.MouseEvent, item: LibraryItem) => {
    event.preventDefault();
    event.stopPropagation();
    setMenuConfirmDelete(false);
    setCardMenu({ x: event.clientX, y: event.clientY, item });
  };

  const closeCardMenu = () => {
    setCardMenu(null);
    setMenuConfirmDelete(false);
  };

  // 右键菜单的作用目标：批量模式下，如果右键的正是已选中项且选中数 > 1，
  // 则「改分级 / 删除」这类操作批量作用于全部选中项；否则只作用于当前这一项。
  const cardMenuTargets = useMemo(() => {
    if (!cardMenu) {
      return [] as string[];
    }
    if (batchMode && batchSelection.length > 1 && batchSelection.includes(cardMenu.item.id)) {
      return batchSelection;
    }
    return [cardMenu.item.id];
  }, [cardMenu, batchMode, batchSelection]);

  // 目标项已存在的分级集合：只有全部条目分级一致时才在菜单里高亮对应按钮
  const cardMenuTargetRatings = useMemo(() => {
    const ratings = new Set<number>();
    for (const item of items) {
      if (cardMenuTargets.includes(item.id)) {
        ratings.add(item.rating);
      }
    }
    return ratings;
  }, [items, cardMenuTargets]);

  const quickSetRating = async (rating: number) => {
    const targets = cardMenuTargets;
    if (menuBusy || targets.length === 0) {
      return;
    }
    setMenuBusy(true);
    try {
      await invoke("bulk_update_metadata", {
        resourceRoot,
        patches: targets.map((id) => ({ category, itemId: id, rating, addTags: [] })),
      });
      clearLibraryIndexCache(resourceRoot);
      setRefreshKey((key) => key + 1);
      const label = rating === 0 ? "全年龄" : rating === 1 ? "R15" : "18+";
      setSavedToast(targets.length > 1 ? `已把 ${targets.length} 个条目设为${label}` : `已设为${label}`);
      closeCardMenu();
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "修改分级失败");
    } finally {
      setMenuBusy(false);
    }
  };

  const quickDelete = async () => {
    if (!menuConfirmDelete) {
      setMenuConfirmDelete(true);
      window.setTimeout(() => setMenuConfirmDelete(false), 4000);
      return;
    }
    const targets = cardMenuTargets;
    if (menuBusy || targets.length === 0) {
      return;
    }
    setMenuBusy(true);
    try {
      for (const id of targets) {
        await invoke("delete_library_item", { resourceRoot, category, itemId: id });
      }
      clearLibraryIndexCache(resourceRoot);
      setRefreshKey((key) => key + 1);
      setSavedToast(targets.length > 1 ? `已删除 ${targets.length} 个条目` : "已删除");
      // 删除后把已删除项从批量选中里摘掉，避免残留不存在的 id
      setBatchSelection((previous) => previous.filter((id) => !targets.includes(id)));
      closeCardMenu();
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "删除失败");
    } finally {
      setMenuBusy(false);
    }
  };

  const submitRename = async () => {
    if (!renameTarget || menuBusy) {
      return;
    }
    setMenuBusy(true);
    try {
      await invoke("rename_library_item", {
        resourceRoot,
        category,
        itemId: renameTarget.id,
        title: renameValue,
      });
      clearLibraryIndexCache(resourceRoot);
      setRefreshKey((key) => key + 1);
      setSavedToast("已重命名");
      setRenameTarget(null);
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "重命名失败");
    } finally {
      setMenuBusy(false);
    }
  };

  const applyBatchRating = async (rating: number) => {
    if (batchSelection.length === 0 || batchBusy) {
      return;
    }
    setBatchBusy(true);
    try {
      await invoke("bulk_update_metadata", {
        resourceRoot,
        patches: batchSelection.map((id) => ({ category, itemId: id, rating, addTags: [] })),
      });
      refreshAfterBatch();
      setSavedToast(
        `已把 ${batchSelection.length} 个条目设为${rating === 0 ? "全年龄" : rating === 1 ? "R15" : "18+"}`,
      );
      setBatchSelection([]);
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "批量修改分级失败");
    } finally {
      setBatchBusy(false);
    }
  };

  const applyBatchTag = async () => {
    const tag = batchTagInput.trim();
    if (!tag || batchSelection.length === 0 || batchBusy) {
      return;
    }
    setBatchBusy(true);
    try {
      await invoke("bulk_update_metadata", {
        resourceRoot,
        patches: batchSelection.map((id) => ({ category, itemId: id, addTags: [tag] })),
      });
      refreshAfterBatch();
      setSavedToast(`已给 ${batchSelection.length} 个条目加上标签「${tag}」`);
      setBatchTagInput("");
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "批量加标签失败");
    } finally {
      setBatchBusy(false);
    }
  };

  // 选中条目里已经存在的标签（用于一键移除）
  const batchTagPool = useMemo(() => {
    if (batchSelection.length === 0) {
      return [] as string[];
    }
    const counts = new Map<string, number>();
    for (const item of items) {
      if (!batchSelection.includes(item.id)) {
        continue;
      }
      for (const tag of item.tags) {
        counts.set(tag, (counts.get(tag) ?? 0) + 1);
      }
    }
    return [...counts.entries()]
      .sort((left, right) => right[1] - left[1])
      .slice(0, 10)
      .map(([tag]) => tag);
  }, [items, batchSelection]);

  const applyBatchRemoveTag = async (tag: string) => {
    if (batchSelection.length === 0 || batchBusy) {
      return;
    }
    setBatchBusy(true);
    try {
      await invoke("bulk_update_metadata", {
        resourceRoot,
        patches: batchSelection.map((id) => ({ category, itemId: id, removeTags: [tag] })),
      });
      refreshAfterBatch();
      setSavedToast(`已从 ${batchSelection.length} 个条目移除标签「${tag}」`);
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "移除标签失败");
    } finally {
      setBatchBusy(false);
    }
  };

  const openBatchCoverPicker = async () => {
    if (batchSelection.length === 0 || batchBusy) {
      return;
    }
    setBatchCoverLoading(true);
    try {
      const index = await loadLibraryIndex(resourceRoot);
      setBatchCoverItems(filterLibraryIndex(index, ratingFilter).images);
      setBatchCoverOpen(true);
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "读取图片库失败");
    } finally {
      setBatchCoverLoading(false);
    }
  };

  const applyBatchCover = async (imageUrl: string) => {
    if (batchSelection.length === 0) {
      return;
    }
    setBatchBusy(true);
    try {
      const response = await fetch(imageUrl);
      if (!response.ok) {
        throw new Error("读取图片失败");
      }
      const blob = await response.blob();
      const buffer = await blob.arrayBuffer();
      const bytes = new Uint8Array(buffer);
      let binary = "";
      const chunk = 0x8000;
      for (let index = 0; index < bytes.length; index += chunk) {
        binary += String.fromCharCode(...bytes.subarray(index, index + chunk));
      }
      const data = btoa(binary);
      const name = decodeURIComponent(imageUrl.split("/").pop() ?? "cover.jpg").split("?")[0];

      for (const id of batchSelection) {
        await invoke("set_item_cover", {
          resourceRoot,
          category,
          itemId: id,
          image: { name, data },
        });
      }
      refreshAfterBatch();
      setSavedToast(`已为 ${batchSelection.length} 个条目设置封面`);
      setBatchCoverOpen(false);
      setBatchSelection([]);
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "批量设置封面失败");
    } finally {
      setBatchBusy(false);
    }
  };

  const deleteSelected = async () => {
    if (batchSelection.length === 0 || batchBusy) {
      return;
    }
    if (!batchConfirmDelete) {
      setBatchConfirmDelete(true);
      window.setTimeout(() => setBatchConfirmDelete(false), 4000);
      return;
    }

    setBatchBusy(true);
    try {
      for (const id of batchSelection) {
        await invoke("delete_library_item", { resourceRoot, category, itemId: id });
      }
      refreshAfterBatch();
      setSavedToast(`已删除 ${batchSelection.length} 个条目`);
      setBatchSelection([]);
      setBatchConfirmDelete(false);
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "批量删除失败");
    } finally {
      setBatchBusy(false);
    }
  };

  // 视频卡片：默认自适应（像图片/漫画一样均分排列），切到自定义才用固定宽高
  const useCustomVideoLayout = isVideoCategory && !videoAutoLayout;

  const layout = useMemo(() => {
    const { width, height } = gridSize;

    if (width <= 0 || height <= 0) {
      return FALLBACK_LAYOUT;
    }

    const cardWidthBase = useCustomVideoLayout ? videoCardWidth : CARD_MIN_WIDTH;
    // 最小 1 列：宽度超过网格可用宽度时允许单列展示（不横向溢出）
    const cols = Math.max(1, Math.floor((width + GRID_GAP) / (cardWidthBase + GRID_GAP)));
    const cardWidth = useCustomVideoLayout
      ? Math.min(videoCardWidth, width)
      : (width - (cols - 1) * GRID_GAP) / cols;
    const cardHeight = useCustomVideoLayout ? videoCardHeight : cardWidth * CARD_ASPECT;
    const rows = Math.max(1, Math.floor((height + GRID_GAP) / (cardHeight + GRID_GAP)));

    // 视频自定义布局支持手动指定每页数量；0 表示按一屏自适应
    const pageSize = useCustomVideoLayout && videoPageSize > 0 ? videoPageSize : cols * rows;

    // 显式行高：grid 自动行会被卡片内文字高度带偏（128px），导致卡片溢出压住下一行
    return { cols, rows, pageSize, cardWidth, cardHeight };
  }, [gridSize, useCustomVideoLayout, videoCardWidth, videoCardHeight, videoPageSize]);

  const effectivePageSize = isVideoCategory && videoPageSize > 0 ? videoPageSize : layout.pageSize;
  const pageCount = Math.max(1, Math.ceil(visibleItems.length / effectivePageSize));
  const currentPage = Math.min(page, pageCount - 1);

  // 下一个顺序分组文件夹名（videos→video_N、images→img_N、games→game_N、comics→comic_N），只用于预览
  const nextGroupFolder = useMemo(() => {
    const prefix =
      category === "images" ? "img" : category === "games" ? "game" : category === "comics" ? "comic" : category === "music" ? "music" : category === "live2d" ? "live2d" : "video";
    let maxNumber = 0;
    const pattern = new RegExp(`^${prefix}_(\\d+)$`);
    for (const item of items) {
      const match = item.id.match(pattern);
      if (match) {
        maxNumber = Math.max(maxNumber, Number.parseInt(match[1], 10));
      }
    }
    return `${prefix}_${maxNumber + 1}`;
  }, [items, category]);

  // 「加入已有漫画 / 视频」选择列表：遵守当前分级过滤，避免在受限模式下露出标题
  const attachableItems = useMemo(
    () => items.filter((item) => item.rating <= ratingFilter),
    [items, ratingFilter],
  );

  // 快捷创建游戏分组文件夹并打开对应目录
  const handleCreateGameFolder = async () => {
    setCreatingGame(true);
    try {
      const groupId = await invoke<string>("create_game_group", { resourceRoot, rating: ratingFilter });
      clearLibraryIndexCache(resourceRoot);
      setRefreshKey((key) => key + 1);
      setSavedToast(`已创建并打开 ${groupId}`);
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "创建文件夹失败");
    } finally {
      setCreatingGame(false);
    }
  };

  // 快捷新建 live2d 角色分组
  const handleCreateLive2dGroup = async () => {
    setCreatingLive2d(true);
    try {
      const groupId = await invoke<string>("create_live2d_group", { resourceRoot, rating: ratingFilter });
      clearLibraryIndexCache(resourceRoot);
      setRefreshKey((key) => key + 1);
      setSavedToast(`已创建角色 ${groupId}，点进去添加 PSD 和模型`);
    } catch (currentError) {
      setSavedToast(currentError instanceof Error ? currentError.message : "创建角色失败");
    } finally {
      setCreatingLive2d(false);
    }
  };

  const pageItems = useMemo(
    () => visibleItems.slice(currentPage * effectivePageSize, (currentPage + 1) * effectivePageSize),
    [visibleItems, currentPage, effectivePageSize],
  );

  // 分类、排序、收藏或条目数量变化时回到第一页；刚添加完则跳到最新项所在页
  useEffect(() => {
    if (jumpToNewestRef.current) {
      jumpToNewestRef.current = false;
      setPage(Number.MAX_SAFE_INTEGER);
    } else {
      setPage(rememberedPages.get(pageKey)??0);
    }
  }, [category, sortMode]);

  return (
    <section
      className={cn(
        "glass-panel relative flex h-full min-h-0 flex-col rounded-[32px] p-5",
        fullscreen && "fixed inset-0 z-50 rounded-none",
      )}
      style={
        fullscreen
          ? {
              // 全屏时用粉色磨砂玻璃盖住背后的应用界面（inline 覆盖 .glass-panel 的半透明背景）
              // 不再叠加全屏 backdrop-filter：整屏 blur 会持续占用 GPU，却没有实际观感收益
              background:
                "linear-gradient(165deg, rgba(64, 24, 52, 0.94), rgba(30, 13, 36, 0.97))",
              border: "none",
            }
          : undefined
      }
    >
      {!hideHeader && !fullscreen ? (
        <div className="mb-3 flex items-center justify-between gap-3">
          <div className="flex min-w-0 items-baseline gap-2">
            <p className="shrink-0 text-xs uppercase tracking-[0.2em] text-white/45">{meta.title}</p>
            <p className="truncate text-[11px] text-white/30">{meta.description}</p>
          </div>
          <div className="flex items-center gap-3">
            <span className="glass-chip px-3 py-1 text-xs text-white/72">
              {visibleItems.length} 项{favoritesOnly ? "收藏" : "内容"}
            </span>
            {category === "games" ? (
              <button
                type="button"
                onClick={() => void handleCreateGameFolder()}
                disabled={creatingGame}
                className="inline-flex items-center gap-1.5 rounded-full border border-sky-300/40 bg-sky-300/15 px-4 py-2 text-xs font-medium text-sky-100 transition hover:bg-sky-300/25 disabled:opacity-60"
              >
                <FolderPlus className="h-3.5 w-3.5" />
                {creatingGame ? "创建中…" : "新建游戏"}
              </button>
            ) : category === "live2d" ? (
              <button
                type="button"
                onClick={() => void handleCreateLive2dGroup()}
                disabled={creatingLive2d}
                className="inline-flex items-center gap-1.5 rounded-full border border-fuchsia-300/40 bg-fuchsia-300/15 px-4 py-2 text-xs font-medium text-fuchsia-100 transition hover:bg-fuchsia-300/25 disabled:opacity-60"
              >
                <FolderPlus className="h-3.5 w-3.5" />
                {creatingLive2d ? "创建中…" : "新建角色"}
              </button>
            ) : null}
            <button
              type="button"
              onClick={() => {
                clearLibraryIndexCache(resourceRoot);
                setRefreshKey((key) => key + 1);
                setSavedToast("已重新扫描素材库");
              }}
              title="重新扫描素材库（删除或外部改动后可用）"
              className="inline-flex items-center gap-1.5 rounded-full border border-white/16 bg-white/8 px-3 py-1.5 text-xs text-white/70 transition hover:bg-white/16"
            >
              <RotateCcw className="h-3.5 w-3.5" />
              刷新
            </button>
            <button
              type="button"
              onClick={() => (batchMode ? exitBatchMode() : setBatchMode(true))}
              title="批量整理：多选后统一改分级 / 加标签 / 设封面 / 删除"
              className={`inline-flex items-center gap-1.5 rounded-full border px-3 py-1.5 text-xs transition ${
                batchMode
                  ? "border-emerald-300/55 bg-emerald-300/20 text-emerald-50"
                  : "border-white/16 bg-white/8 text-white/76 hover:bg-white/16"
              }`}
            >
              <ListChecks className="h-3.5 w-3.5" />
              {batchMode ? "退出批量" : "批量"}
            </button>
            <button
              type="button"
              onClick={() =>
                setCardInfoMode(
                  cardInfoMode === "full" ? "compact" : cardInfoMode === "compact" ? "hidden" : "full",
                )
              }
              title="卡片信息：完整 → 简洁 → 隐藏（所有分类通用）"
              className={`inline-flex items-center gap-1.5 rounded-full border px-3 py-1.5 text-xs transition ${
                cardInfoMode === "hidden"
                  ? "border-white/12 bg-white/4 text-white/45"
                  : "border-white/16 bg-white/8 text-white/76 hover:bg-white/16"
              }`}
            >
              {cardInfoMode === "hidden" ? <EyeOff className="h-3.5 w-3.5" /> : <Eye className="h-3.5 w-3.5" />}
              {cardInfoMode === "full" ? "完整信息" : cardInfoMode === "compact" ? "简洁信息" : "隐藏信息"}
            </button>
            <TagFilterControl tags={allTags} scope={category} />
            <select
              value={sortMode}
              onChange={(event) => {setPage(0);setSortMode(event.target.value as SortMode);}}
              className="rounded-full border border-white/20 bg-white/10 px-4 py-2 text-xs text-white outline-none transition focus:border-white/36 focus:bg-white/14"
            >
              {sortOptions.map((option) => (
                <option key={option.value} value={option.value} className="bg-slate-900 text-white">
                  {option.label}
                </option>
              ))}
            </select>
          </div>
        </div>
      ) : null}

      {/* 已选标签条：只在有筛选时出现，省一行高度 */}
      {tagFilter.length > 0 ? (
        <div className="mb-2 flex shrink-0 flex-wrap items-center gap-1.5">
          <Tag className="h-3.5 w-3.5 shrink-0 text-white/35" />
          {allTags.slice(0, 16).map((tag) => {
            const active = tagFilter.includes(tag);
            return (
              <button
                key={tag}
                type="button"
                onClick={() => toggleTagFilter(category, tag)}
                className={`rounded-full border px-2.5 py-1 text-[11px] transition ${
                  active
                    ? "border-sky-300/50 bg-sky-300/20 text-sky-100"
                    : "border-white/14 bg-white/6 text-white/58 hover:bg-white/12 hover:text-white/85"
                }`}
              >
                {tag}
              </button>
            );
          })}
          {allTags.length > 16 ? (
            <span className="text-[11px] text-white/30">还有 {allTags.length - 16} 个，点右侧「标签」看全部</span>
          ) : null}
          {tagFilter.length > 0 ? (
            <button
              type="button"
              onClick={() => clearTagFilter(category)}
              className="rounded-full border border-rose-300/30 bg-rose-300/10 px-2.5 py-1 text-[11px] text-rose-100 transition hover:bg-rose-300/20"
            >
              清除筛选（{tagFilter.length}）
            </button>
          ) : null}
        </div>
      ) : null}

      {/* 批量整理操作条 */}
      {batchMode ? (
        <div className="mb-2 flex shrink-0 flex-wrap items-center gap-1.5 rounded-[14px] border border-emerald-300/25 bg-emerald-300/8 px-3 py-2">
          <span className="text-xs font-medium text-emerald-100">已选 {batchSelection.length} 个</span>
          <button
            type="button"
            onClick={() => setBatchSelection(visibleItems.map((item) => item.id))}
            className="rounded-full border border-white/16 bg-white/8 px-2.5 py-1 text-[11px] text-white/70 transition hover:bg-white/16"
          >
            全选本页
          </button>
          <button
            type="button"
            onClick={() => setBatchSelection([])}
            className="rounded-full border border-white/16 bg-white/8 px-2.5 py-1 text-[11px] text-white/60 transition hover:bg-white/16"
          >
            清空
          </button>

          <span className="mx-1 h-4 w-px bg-white/15" />
          <span className="text-[11px] text-white/45">分级</span>
          {(
            [
              [0, "全年龄"],
              [1, "R15"],
              [2, "18+"],
            ] as Array<[number, string]>
          ).map(([value, label]) => (
            <button
              key={value}
              type="button"
              disabled={batchBusy || batchSelection.length === 0}
              onClick={() => void applyBatchRating(value)}
              className="rounded-full border border-white/16 bg-white/8 px-2.5 py-1 text-[11px] text-white/75 transition hover:bg-white/16 disabled:opacity-35"
            >
              {label}
            </button>
          ))}

          <span className="mx-1 h-4 w-px bg-white/15" />
          <input
            value={batchTagInput}
            list="batch-tag-options"
            onChange={(event) => setBatchTagInput(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                void applyBatchTag();
              }
            }}
            placeholder="标签名 / 可下拉选已有"
            className="w-36 rounded-full border border-white/16 bg-black/25 px-3 py-1 text-[11px] text-white outline-none placeholder:text-white/25 focus:border-sky-300/50"
          />
          <datalist id="batch-tag-options">
            {allTags.map((tag) => (
              <option key={tag} value={tag} />
            ))}
          </datalist>
          <button
            type="button"
            disabled={batchBusy || !batchTagInput.trim() || batchSelection.length === 0}
            onClick={() => void applyBatchTag()}
            className="rounded-full border border-white/16 bg-white/8 px-2.5 py-1 text-[11px] text-white/75 transition hover:bg-white/16 disabled:opacity-35"
          >
            加标签
          </button>
          {batchTagPool.map((tag) => (
            <button
              key={tag}
              type="button"
              disabled={batchBusy}
              onClick={() => void applyBatchRemoveTag(tag)}
              title={`从选中条目移除「${tag}」`}
              className="inline-flex items-center gap-1 rounded-full border border-rose-300/28 bg-rose-300/10 px-2 py-1 text-[10px] text-rose-100/85 transition hover:bg-rose-300/22 disabled:opacity-40"
            >
              {tag}
              <X className="h-2.5 w-2.5" />
            </button>
          ))}
          <button
            type="button"
            disabled={batchBusy || batchSelection.length === 0}
            onClick={() => void openBatchCoverPicker()}
            className="rounded-full border border-white/16 bg-white/8 px-2.5 py-1 text-[11px] text-white/75 transition hover:bg-white/16 disabled:opacity-35"
          >
            设封面
          </button>
          <button
            type="button"
            disabled={batchBusy || batchSelection.length === 0}
            onClick={() => void deleteSelected()}
            className={`rounded-full border px-2.5 py-1 text-[11px] transition disabled:opacity-35 ${
              batchConfirmDelete
                ? "border-rose-300/70 bg-rose-400/30 text-rose-50"
                : "border-rose-300/30 bg-white/8 text-rose-200 hover:bg-rose-300/20"
            }`}
          >
            {batchConfirmDelete ? "再点一次确认删除" : "删除"}
          </button>
          {batchBusy ? <Loader2 className="h-3.5 w-3.5 animate-spin text-emerald-200" /> : null}
        </div>
      ) : null}

      {(category !== "screenshots" &&
        (isVideoCategory || category === "comics" || category === "images" || category === "music" || category === "novels")) &&
      !fullscreen ? (
        <div className="mb-3 flex shrink-0 flex-wrap items-center gap-x-4 gap-y-2 rounded-[14px] border border-white/12 bg-white/6 px-4 py-2">
          <button
            type="button"
            onClick={() => setAddModalOpen(true)}
            className="inline-flex items-center gap-1.5 rounded-full border border-white/16 bg-white/8 px-3 py-1.5 text-xs text-white/76 transition hover:bg-white/16"
          >
            <Plus className="h-3.5 w-3.5" />
            新增
          </button>
          {category === "comics" ? (
            <ComicSearchBox items={items} onSelect={(item) => navigate(`/comics/${item.id}`)} />
          ) : null}
          {isVideoCategory ? (
            <>
              <button
                type="button"
                onClick={() => setVideoAutoLayout(!videoAutoLayout)}
                title={videoAutoLayout ? "当前自适应，点击切换为自定义尺寸" : "当前自定义，点击切换为自适应"}
                className="inline-flex items-center gap-1.5 rounded-full border border-white/16 bg-white/8 px-3 py-1.5 text-xs text-white/82 transition hover:bg-white/16"
              >
                {videoAutoLayout ? "自适应" : "自定义尺寸"}
              </button>
              {!videoAutoLayout ? (
                <>
                  <CardSizeControl
                    label="卡片宽度"
                    value={videoCardWidth}
                    min={VIDEO_CARD_WIDTH_MIN}
                    max={VIDEO_CARD_WIDTH_MAX}
                    suffix="px"
                    onChange={setVideoCardWidth}
                  />

                  <CardSizeControl
                    label="卡片高度"
                    value={videoCardHeight}
                    min={VIDEO_CARD_HEIGHT_MIN}
                    max={VIDEO_CARD_HEIGHT_MAX}
                    suffix="px"
                    onChange={setVideoCardHeight}
                  />
                </>
              ) : null}

              <button
                type="button"
                onClick={() => setVideoShowInfo(!videoShowInfo)}
                title={videoShowInfo ? "隐藏卡片信息" : "显示卡片信息"}
                className="inline-flex items-center gap-1.5 rounded-full border border-white/16 bg-white/8 px-3 py-1.5 text-xs text-white/82 transition hover:bg-white/16"
              >
                {videoShowInfo ? <Eye className="h-3.5 w-3.5" /> : <EyeOff className="h-3.5 w-3.5" />}
                {videoShowInfo ? "信息开" : "信息关"}
              </button>

              <div className="flex items-center gap-1 rounded-full border border-white/16 bg-white/8 p-1">
                <button
                  type="button"
                  onClick={() => setVideoFitMode("cover")}
                  title="裁剪铺满卡片"
                  className={cn(
                    "rounded-full px-3 py-0.5 text-xs transition",
                    videoFitMode === "cover"
                      ? "bg-sky-300/22 text-sky-100"
                      : "text-white/62 hover:text-white/88",
                  )}
                >
                  填充
                </button>
                <button
                  type="button"
                  onClick={() => setVideoFitMode("contain")}
                  title="完整显示整段画面（比例不符时留黑边）"
                  className={cn(
                    "rounded-full px-3 py-0.5 text-xs transition",
                    videoFitMode === "contain"
                      ? "bg-sky-300/22 text-sky-100"
                      : "text-white/62 hover:text-white/88",
                  )}
                >
                  完整
                </button>
              </div>

              <PageSizeControl value={effectivePageSize} onChange={setVideoPageSize} />
            </>
          ) : null}

          <button
            type="button"
            onClick={() => setFullscreen(true)}
            title="全屏浏览（只显示卡片，鼠标移动显示控制台）"
            className="inline-flex items-center gap-1.5 rounded-full border border-white/16 bg-white/8 px-3 py-1.5 text-xs text-white/76 transition hover:bg-white/16"
          >
            <Maximize2 className="h-3.5 w-3.5" />
            全屏
          </button>
        </div>
      ) : null}

      {category !== "screenshots" &&
        (isVideoCategory || category === "comics" || category === "images" || category === "music" || category === "novels") && (
        <AddItemsModal
          open={addModalOpen}
          category={category}
          resourceRoot={resourceRoot}
          nextGroupFolder={nextGroupFolder}
          existingItems={category === "comics" || category === "videos" ? attachableItems : undefined}
          onClose={() => setAddModalOpen(false)}
          onOpenRequest={() => setAddModalOpen(true)}
          onAdded={() => {
            // 清掉索引缓存，否则 loadLibraryIndex 返回旧数据，列表不刷新
            clearLibraryIndexCache(resourceRoot);
            jumpToNewestRef.current = true;
            setRefreshKey((key) => key + 1);
          }}
        />
      )}

      {cardMenu ? (
        <>
          <div className="fixed inset-0 z-[70]" onClick={closeCardMenu} onContextMenu={(event) => { event.preventDefault(); closeCardMenu(); }} />
          <div
            className="fixed z-[71] w-52 overflow-hidden rounded-[14px] border border-white/12 bg-[#12101a]/96 p-1.5 shadow-[0_18px_50px_rgba(0,0,0,0.5)] backdrop-blur-md"
            style={{
              left: Math.min(cardMenu.x, window.innerWidth - 220),
              top: Math.min(cardMenu.y, window.innerHeight - 320),
            }}
            onClick={(event) => event.stopPropagation()}
          >
            <p className="truncate px-2.5 py-1 text-[10px] text-white/35">{cardMenu.item.altName ?? cardMenu.item.title}</p>
            {cardMenuTargets.length > 1 ? (
              <p className="px-2.5 pb-1 text-[10px] text-emerald-200/90">作用于已选 {cardMenuTargets.length} 个条目</p>
            ) : null}
            <div className="my-1 h-px bg-white/10" />
            <p className="px-2.5 pb-1 pt-1 text-[10px] text-white/30">切换分级</p>
            <div className="flex gap-1 px-1.5 pb-1">
              {(
                [
                  [0, "全年龄"],
                  [1, "R15"],
                  [2, "18+"],
                ] as Array<[number, string]>
              ).map(([value, label]) => (
                <button
                  key={value}
                  type="button"
                  disabled={menuBusy}
                  onClick={() => void quickSetRating(value)}
                  className={`flex-1 rounded-[8px] border px-1 py-1 text-[11px] transition disabled:opacity-40 ${
                    cardMenuTargetRatings.size === 1 && cardMenuTargetRatings.has(value)
                      ? "border-sky-300/50 bg-sky-300/20 text-sky-50"
                      : "border-white/14 bg-white/6 text-white/70 hover:bg-white/14"
                  }`}
                >
                  {label}
                </button>
              ))}
            </div>
            <div className="my-1 h-px bg-white/10" />
            <button
              type="button"
              onClick={() => {
                setRenameTarget(cardMenu.item);
                setRenameValue(cardMenu.item.altName ?? cardMenu.item.title);
                closeCardMenu();
              }}
              className="flex w-full items-center gap-2 rounded-[9px] px-2.5 py-2 text-left text-xs text-white/80 transition hover:bg-white/10"
            >
              重命名
            </button>
            <button
              type="button"
              onClick={() => {
                toggleFavorite(category, cardMenu.item.id);
                closeCardMenu();
              }}
              className="flex w-full items-center gap-2 rounded-[9px] px-2.5 py-2 text-left text-xs text-white/80 transition hover:bg-white/10"
            >
              {favoriteIds.includes(`${category}/${cardMenu.item.id}`) ? "取消收藏" : "加入收藏"}
            </button>
            <button
              type="button"
              onClick={() => {
                closeCardMenu();
                navigate(`/${category}/${cardMenu.item.id}`);
              }}
              className="flex w-full items-center gap-2 rounded-[9px] px-2.5 py-2 text-left text-xs text-white/80 transition hover:bg-white/10"
            >
              打开详情
            </button>
            <div className="my-1 h-px bg-white/10" />
            <button
              type="button"
              disabled={menuBusy}
              onClick={() => void quickDelete()}
              className="flex w-full items-center gap-2 rounded-[9px] px-2.5 py-2 text-left text-xs text-rose-200 transition hover:bg-rose-300/15 disabled:opacity-40"
            >
              {menuConfirmDelete
                ? cardMenuTargets.length > 1
                  ? `再点一次确认删除 ${cardMenuTargets.length} 个`
                  : "再点一次确认删除"
                : cardMenuTargets.length > 1
                  ? `删除这 ${cardMenuTargets.length} 个`
                  : "删除"}
            </button>
          </div>
        </>
      ) : null}

      {renameTarget ? (
        <div className="fixed inset-0 z-[80] grid place-items-center bg-black/60 px-4 backdrop-blur-sm">
          <div className="glass-panel w-[420px] max-w-full rounded-[22px] p-5">
            <p className="text-sm font-semibold text-white">重命名</p>
            <p className="mt-1 text-[11px] text-white/40">只改显示名，不动文件夹名。</p>
            <input
              autoFocus
              value={renameValue}
              onChange={(event) => setRenameValue(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") {
                  void submitRename();
                }
                if (event.key === "Escape") {
                  setRenameTarget(null);
                }
              }}
              className="mt-3 w-full rounded-[12px] border border-white/16 bg-black/30 px-3 py-2 text-sm text-white outline-none focus:border-sky-300/50"
            />
            <div className="mt-4 flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setRenameTarget(null)}
                className="rounded-full border border-white/16 bg-white/8 px-4 py-1.5 text-xs text-white/70 transition hover:bg-white/16"
              >
                取消
              </button>
              <button
                type="button"
                disabled={menuBusy}
                onClick={() => void submitRename()}
                className="rounded-full border border-sky-300/45 bg-sky-300/20 px-4 py-1.5 text-xs text-sky-50 transition hover:bg-sky-300/30 disabled:opacity-40"
              >
                保存
              </button>
            </div>
          </div>
        </div>
      ) : null}

      <ImageCoverPicker
        open={batchCoverOpen}
        loading={batchCoverLoading}
        items={batchCoverItems}
        onClose={() => setBatchCoverOpen(false)}
        onPick={(imageUrl) => void applyBatchCover(imageUrl)}
      />

      {loading ? (
        <div className="flex flex-1 items-center justify-center text-sm text-white/62">正在读取真实素材目录...</div>
      ) : error ? (
        <div className="flex flex-1 items-center justify-center text-sm text-rose-100/82">{error}</div>
      ) : items.length === 0 ? (
        <div className="flex flex-1 items-center justify-center text-sm text-white/58">当前分类下还没有可展示内容</div>
      ) : visibleItems.length === 0 ? (
        <div className="flex flex-1 items-center justify-center text-sm text-white/58">还没有收藏的内容，在卡片右上角点星标即可收藏</div>
      ) : (
        <>
          <div
            ref={gridAreaRef}
            className="grid min-h-0 flex-1 content-start gap-4 overflow-y-auto pr-1"
            style={{
              gridTemplateColumns: `repeat(${layout.cols}, ${
                useCustomVideoLayout ? videoCardWidth : layout.cardWidth
              }px)`,
              gridAutoRows: `${layout.cardHeight}px`,
              justifyContent: useCustomVideoLayout ? "center" : undefined,
            }}
          >
            {pageItems.map((item) => (
              <LibraryCard
                key={item.id}
                item={item}
                previewMode={previewMode}
                imagePreviewBehavior={imagePreviewBehavior}
                videoPreviewBehavior={videoPreviewBehavior}
                videoProgress={videoProgress}
                videoMuted={videoMuted}
                videoSoundMode={videoSoundMode}
                videoFitMode={videoFitMode}
                infoMode={
                  cardInfoMode === "hidden" || (isVideoCategory && !videoShowInfo) ? "hidden" : cardInfoMode
                }
                favorite={favoriteIds.includes(`${category}/${item.id}`)}
                selected={selectedModeActive && selectedVideoIds.includes(item.id)}
                batchSelected={batchMode && batchSelection.includes(item.id)}
                onToggleBatch={batchMode ? () => toggleBatchItem(item.id) : undefined}
                onToggleFavorite={() => toggleFavorite(category, item.id)}
                onContextMenu={(event) => openCardMenu(event, item)}
                onSelect={
                  selectedModeActive
                    ? (current) => {
                        setSelectedVideoIds((previous) =>
                          previous.includes(current.id)
                            ? previous.filter((id) => id !== current.id)
                            : [...previous, current.id],
                        );
                      }
                    : undefined
                }
                onClick={(current) => navigate(`/${category}/${current.id}`)}
              />
            ))}
          </div>

          {isVideoCategory && !fullscreen ? (
            <div className="mt-3 flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2 rounded-[14px] border border-white/14 bg-white/7 px-4 py-2">
              <VideoProgressControl
                videoProgress={videoProgress}
                onProgressChange={setVideoProgress}
              />
              <SoundModeControl
                videoMuted={videoMuted}
                onToggleMuted={() => setVideoMuted(!videoMuted)}
                videoSoundMode={videoSoundMode}
                onSoundModeChange={setVideoSoundMode}
              />
            </div>
          ) : null}

          {pageCount > 1 && !fullscreen ? (
            <div className="mt-3 flex shrink-0 items-center justify-between gap-3">
              <span className="text-xs text-white/62">
                共 {visibleItems.length} 项 · 第 {currentPage + 1} / {pageCount} 页
              </span>
              <PageNav current={currentPage} total={pageCount} onGoto={setPage} />
            </div>
          ) : null}

          {/* 全屏模式：浮动顶部/底部控制台，鼠标不动自动隐藏 */}
          {isVideoCategory && fullscreen ? (
            <>
              <div
                className={cn(
                  "absolute left-4 right-4 top-4 z-10 flex flex-wrap items-center justify-between gap-x-4 gap-y-2 rounded-[16px] border border-white/14 bg-black/55 px-4 py-2.5 backdrop-blur-md transition-all duration-300",
                  controlsVisible ? "translate-y-0 opacity-100" : "pointer-events-none -translate-y-3 opacity-0",
                )}
              >
                <div className="min-w-0">
                  <p className="text-[10px] uppercase tracking-[0.24em] text-white/48">{meta.title}</p>
                  <h3 className="truncate text-sm font-semibold text-white">
                    {meta.description} · {visibleItems.length} 项
                  </h3>
                </div>

                <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                  <CardSizeControl
                    label="宽度"
                    value={videoCardWidth}
                    min={VIDEO_CARD_WIDTH_MIN}
                    max={VIDEO_CARD_WIDTH_MAX}
                    suffix="px"
                    onChange={setVideoCardWidth}
                  />
                  <CardSizeControl
                    label="高度"
                    value={videoCardHeight}
                    min={VIDEO_CARD_HEIGHT_MIN}
                    max={VIDEO_CARD_HEIGHT_MAX}
                    suffix="px"
                    onChange={setVideoCardHeight}
                  />
                  <PageSizeControl value={effectivePageSize} onChange={setVideoPageSize} />
                </div>

                <button
                  type="button"
                  onClick={() => setFullscreen(false)}
                  title="退出全屏"
                  className="inline-flex shrink-0 items-center gap-1.5 rounded-full border border-white/16 bg-white/8 px-3 py-1.5 text-xs text-white/82 transition hover:bg-white/16"
                >
                  <Minimize2 className="h-3.5 w-3.5" />
                  退出全屏
                </button>
              </div>

              <div
                className={cn(
                  "absolute bottom-4 left-4 right-4 z-10 flex flex-wrap items-center gap-x-3 gap-y-2 rounded-[16px] border border-white/14 bg-black/55 px-4 py-2.5 backdrop-blur-md transition-all duration-300",
                  controlsVisible ? "translate-y-0 opacity-100" : "pointer-events-none translate-y-3 opacity-0",
                )}
              >
                <VideoProgressControl
                  videoProgress={videoProgress}
                  onProgressChange={setVideoProgress}
                />
                <SoundModeControl
                  videoMuted={videoMuted}
                  onToggleMuted={() => setVideoMuted(!videoMuted)}
                  videoSoundMode={videoSoundMode}
                  onSoundModeChange={setVideoSoundMode}
                />
                <div className="ml-auto flex shrink-0 items-center gap-2">
                  <PageNav current={currentPage} total={pageCount} onGoto={setPage} />
                </div>
              </div>
            </>
          ) : null}
        </>
      )}
    </section>
  );
}
