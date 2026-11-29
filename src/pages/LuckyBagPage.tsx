import { ArrowRight, Gift, Loader2, PartyPopper, RefreshCw, Sparkles } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import { categoryMeta, type LibraryItem } from "@/data/library";
import { filterLibraryIndex, loadLibraryIndex, type LibraryIndex } from "@/lib/library-source";
import { pickRandom } from "@/lib/random-pick";
import { useAppStore } from "@/store/useAppStore";

const emptyIndex: LibraryIndex = {
  images: [],
  videos: [],
  games: [],
  comics: [],
  screenshots: [],
  music: [],
  live2d: [],
  novels: [],
};

/** 抽取时的滚动动画时长，让结果有一点「开彩」的感觉 */
const DRAW_DELAY_MS = 700;

/** 幸运福袋：从当前分级可见的馆藏里随机抽一件 */
export default function LuckyBagPage() {
  const navigate = useNavigate();
  const resourceRoot = useAppStore((state) => state.resourceRoot);
  const ratingFilter = useAppStore((state) => state.ratingFilter);
  const [index, setIndex] = useState<LibraryIndex>(emptyIndex);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [refreshKey, setRefreshKey] = useState(0);
  const [drawn, setDrawn] = useState<LibraryItem | null>(null);
  const [drawing, setDrawing] = useState(false);
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    loadLibraryIndex(resourceRoot)
      .then((result) => {
        if (!cancelled) setIndex(result);
      })
      .catch((currentError) => {
        if (!cancelled) {
          setError(currentError instanceof Error ? currentError.message : "读取素材目录失败");
        }
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [resourceRoot, refreshKey]);

  // 抽取动画的定时器要在离开页面时清掉
  useEffect(
    () => () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
      }
    },
    [],
  );

  // 只在「当前分级可见」的范围里抽，全年龄模式自然不会抽到 18+ 内容
  const visibleIndex = useMemo(
    () => filterLibraryIndex(index, ratingFilter),
    [index, ratingFilter],
  );
  const pool = useMemo(
    () => categoryMeta.flatMap((meta) => visibleIndex[meta.key]),
    [visibleIndex],
  );

  const draw = () => {
    if (pool.length === 0 || drawing) {
      return;
    }
    setDrawing(true);
    setDrawn(null);
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
    }
    timerRef.current = window.setTimeout(() => {
      setDrawn(
        pickRandom(
          pool,
          (item) => `${item.category}/${item.id}`,
          drawn ? `${drawn.category}/${drawn.id}` : undefined,
        ),
      );
      setDrawing(false);
      timerRef.current = null;
    }, DRAW_DELAY_MS);
  };

  const meta = drawn
    ? categoryMeta.find((entry) => entry.key === drawn.category)
    : undefined;
  const cover = drawn ? drawn.coverImage ?? drawn.coverThumb : undefined;

  return (
    <section className="glass-panel relative h-full min-h-0 overflow-y-auto rounded-[32px]">
      <div className="mx-auto flex min-h-full w-full max-w-3xl flex-col items-center justify-center px-6 py-10">
        <div className="flex flex-col items-center text-center">
          <div className="relative">
            <div className="absolute inset-0 -z-10 rounded-full bg-fuchsia-400/25 blur-3xl" />
            <div className="grid h-20 w-20 place-items-center rounded-[28px] border border-white/18 bg-white/8">
              <Gift className="h-10 w-10 text-fuchsia-100" />
            </div>
          </div>
          <p className="mt-5 text-xs uppercase tracking-[0.24em] text-white/45">Lucky Bag</p>
          <h2 className="mt-1 text-2xl font-semibold text-white">幸运福袋</h2>
          <p className="mt-2 max-w-md text-sm leading-6 text-white/55">
            从你当前可见的藏馆里随机抽一件藏品。抽取范围只包含当前分级下的内容。
          </p>
          <span className="mt-3 inline-flex items-center gap-1.5 rounded-full border border-white/14 bg-white/8 px-3 py-1 text-[11px] text-white/60">
            <Sparkles className="h-3.5 w-3.5" />
            可抽取 {pool.length} 件
          </span>
        </div>

        {error ? (
          <div className="mt-8 w-full rounded-[20px] border border-rose-300/30 bg-rose-950/30 p-4 text-center text-sm text-rose-200">
            {error}
            <button
              type="button"
              onClick={() => setRefreshKey((key) => key + 1)}
              className="ml-3 rounded-full border border-rose-300/40 px-3 py-1 text-xs text-rose-100 hover:bg-rose-300/15"
            >
              重试
            </button>
          </div>
        ) : null}

        <div className="mt-8 w-full">
          {loading ? (
            <div className="flex items-center justify-center gap-2 py-16 text-sm text-white/55">
              <Loader2 className="h-5 w-5 animate-spin text-fuchsia-200" />
              正在打开福袋…
            </div>
          ) : pool.length === 0 ? (
            <div className="rounded-[22px] border border-white/14 bg-white/6 px-6 py-14 text-center text-sm text-white/55">
              当前可见范围内还没有可以抽取的藏品。
            </div>
          ) : (
            <div className="rounded-[26px] border border-white/12 bg-black/30 p-5">
              {drawing ? (
                <div className="flex h-56 flex-col items-center justify-center gap-3 text-sm text-white/60">
                  <RefreshCw className="h-8 w-8 animate-spin text-fuchsia-200" />
                  正在从藏馆里翻找…
                </div>
              ) : drawn ? (
                <div className="grid gap-5 sm:grid-cols-[200px_minmax(0,1fr)] sm:items-center">
                  <div className="overflow-hidden rounded-[18px] border border-white/16 bg-black/40">
                    {cover ? (
                      <img
                        src={cover}
                        alt={drawn.altName ?? drawn.title}
                        className="h-[240px] w-full object-cover sm:h-[200px]"
                      />
                    ) : (
                      <div className="grid h-[240px] w-full place-items-center text-xs text-white/35 sm:h-[200px]">
                        暂无封面
                      </div>
                    )}
                  </div>
                  <div className="min-w-0">
                    <div className="flex items-center gap-2">
                      <span className="inline-flex items-center gap-1 rounded-full border border-fuchsia-300/35 bg-fuchsia-300/15 px-2.5 py-0.5 text-[10px] text-fuchsia-100">
                        <PartyPopper className="h-3 w-3" />
                        抽中了
                      </span>
                      <span className="rounded-full border border-sky-300/35 bg-sky-300/15 px-2.5 py-0.5 text-[10px] text-sky-100">
                        {meta?.title ?? "馆藏"}
                      </span>
                      {drawn.rating > 0 ? (
                        <span
                          className={`rounded-full border px-2 py-0.5 text-[10px] font-semibold ${
                            drawn.rating === 2
                              ? "border-rose-300/40 bg-rose-950/60 text-rose-200"
                              : "border-amber-300/40 bg-amber-950/60 text-amber-200"
                          }`}
                        >
                          {drawn.rating === 2 ? "18+" : "R15"}
                        </span>
                      ) : null}
                    </div>
                    <h3 className="mt-2.5 line-clamp-2 text-xl font-semibold leading-tight text-white">
                      {drawn.altName ?? drawn.title}
                    </h3>
                    {drawn.altName ? (
                      <p className="mt-0.5 line-clamp-1 text-xs text-white/40">{drawn.title}</p>
                    ) : null}
                    <p className="mt-2 line-clamp-3 text-xs leading-6 text-white/55">
                      {drawn.summary}
                    </p>
                    {drawn.tags.length > 0 ? (
                      <div className="mt-3 flex flex-wrap gap-1.5">
                        {drawn.tags.slice(0, 5).map((tag) => (
                          <span
                            key={tag}
                            className="rounded-full border border-white/14 bg-white/8 px-2 py-0.5 text-[10px] text-white/60"
                          >
                            {tag}
                          </span>
                        ))}
                      </div>
                    ) : null}
                    <button
                      type="button"
                      onClick={() => navigate(`/${drawn.category}/${drawn.id}`)}
                      className="mt-4 inline-flex items-center gap-1.5 rounded-full bg-white/92 px-4 py-1.5 text-xs font-semibold text-slate-900 transition hover:bg-white"
                    >
                      查看详情
                      <ArrowRight className="h-3.5 w-3.5" />
                    </button>
                  </div>
                </div>
              ) : (
                <div className="flex h-56 flex-col items-center justify-center gap-2 text-sm text-white/50">
                  <Gift className="h-10 w-10 text-white/25" />
                  点下面的按钮，看看今天的手气
                </div>
              )}

              <div className="mt-5 flex justify-center">
                <button
                  type="button"
                  onClick={draw}
                  disabled={drawing}
                  className="inline-flex items-center gap-2 rounded-full border border-fuchsia-300/40 bg-fuchsia-400/20 px-6 py-2.5 text-sm font-semibold text-fuchsia-50 transition hover:bg-fuchsia-400/30 disabled:opacity-50"
                >
                  {drawn ? <RefreshCw className="h-4 w-4" /> : <Gift className="h-4 w-4" />}
                  {drawn ? "再抽一次" : "开抽"}
                </button>
              </div>
            </div>
          )}
        </div>
      </div>
    </section>
  );
}
