import { describe, expect, it } from "vitest";
import type { LibraryItem } from "../data/library";
import { filterLibraryIndex, type LibraryIndex } from "./library-source";
import { pickRandom, shuffle } from "./random-pick";

function makeItem(id: string, rating: 0 | 1 | 2): LibraryItem {
  return { id, category: "images", rating } as unknown as LibraryItem;
}

function emptyIndex(): LibraryIndex {
  return {
    images: [],
    videos: [],
    games: [],
    comics: [],
    screenshots: [],
    music: [],
    live2d: [],
    novels: [],
  };
}

describe("shuffle", () => {
  it("keeps the same length and the same elements, without touching the input", () => {
    const input = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    const output = shuffle(input);
    expect(output).toHaveLength(input.length);
    expect([...output].sort((left, right) => left - right)).toEqual(input);
    expect(input).toEqual([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
  });
});

describe("pickRandom", () => {
  it("returns null for an empty pool", () => {
    expect(pickRandom([], (value: number) => String(value))).toBeNull();
  });

  it("avoids the excluded key when more than one candidate exists", () => {
    const pool = [1, 2, 3];
    for (let attempt = 0; attempt < 50; attempt += 1) {
      expect(pickRandom(pool, (value) => String(value), "2")).not.toBe(2);
    }
  });

  it("still returns an item when the excluded key is the only candidate", () => {
    expect(pickRandom([7], (value) => String(value), "7")).toBe(7);
  });
});

describe("lucky draw respects the rating filter", () => {
  it("never draws hidden content in all-ages mode", () => {
    const index = emptyIndex();
    index.images = [makeItem("safe", 0), makeItem("r15", 1), makeItem("adult", 2)];
    const pool = filterLibraryIndex(index, 0).images;
    expect(pool).toHaveLength(1);
    for (let attempt = 0; attempt < 100; attempt += 1) {
      expect(pickRandom(pool, (item) => item.id)?.rating).toBe(0);
    }
  });
});
