/** Fisher–Yates 洗牌；返回打乱后的新数组，不修改入参。 */
export function shuffle<T>(input: readonly T[]): T[] {
  const output = input.slice();
  for (let i = output.length - 1; i > 0; i -= 1) {
    const j = Math.floor(Math.random() * (i + 1));
    [output[i], output[j]] = [output[j], output[i]];
  }
  return output;
}

/**
 * 从池子里随机取一个。命中 excludeKey 时会在其余项里再取，用来避免连续抽到同一个。
 * 池子为空返回 null。
 */
export function pickRandom<T>(
  pool: readonly T[],
  keyOf: (item: T) => string,
  excludeKey?: string,
): T | null {
  if (pool.length === 0) {
    return null;
  }
  const candidates =
    excludeKey && pool.length > 1
      ? pool.filter((item) => keyOf(item) !== excludeKey)
      : pool;
  return candidates[Math.floor(Math.random() * candidates.length)] ?? null;
}
