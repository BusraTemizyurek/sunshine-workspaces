import { describe, expect, it } from "vitest";
import {
  dotVariant,
  formatAic,
  formatCompact,
  formatDuration,
  formatPercent,
  formatSpan,
  formatStatPair,
  formatUsd,
  listQuery,
  parseLabels,
  pollDelay,
  relativeTime,
  shortRelative,
  stateTone,
} from "./format.js";

describe("relativeTime", () => {
  const now = Date.parse("2026-01-10T12:00:00Z");
  it("formats past and future", () => {
    expect(relativeTime("2026-01-10T11:55:00Z", now)).toBe("5 minutes ago");
    expect(relativeTime("2026-01-13T12:00:00Z", now)).toBe("in 3 days");
    expect(relativeTime("2026-01-10T12:00:10Z", now)).toBe("just now");
  });
  it("returns unparseable input unchanged", () => {
    expect(relativeTime("nope", now)).toBe("nope");
  });
});

describe("stateTone / pollDelay", () => {
  it("maps states to tones", () => {
    expect(stateTone("ready")).toBe("ok");
    expect(stateTone("creating")).toBe("running");
    expect(stateTone("hibernated")).toBe("queued");
    expect(stateTone("failed")).toBe("fail");
    expect(stateTone("terminating")).toBe("warn");
    expect(stateTone("terminated")).toBe("dropped");
  });
  it("polls faster while anything is in flight", () => {
    expect(
      pollDelay([
        "ready",
        "hibernated",
      ]),
    ).toBe(20_000);
    expect(
      pollDelay([
        "ready",
        "creating",
      ]),
    ).toBe(5_000);
  });
});

describe("listQuery", () => {
  it("maps q to prefix and skips empty values", () => {
    expect(listQuery({})).toBe("");
    expect(
      listQuery({
        q: " pr-1 ",
        state: "ready",
        cursor: "c",
      }),
    ).toBe("?prefix=pr-1&state=ready&cursor=c");
  });
});

describe("parseLabels", () => {
  it("parses comma separated pairs", () => {
    expect(parseLabels("a=1, b = x=y\n")).toEqual({
      a: "1",
      b: "x=y",
    });
  });
  it("rejects items without a name", () => {
    expect(parseLabels("=1")).toBeTypeOf("string");
  });
});

describe("shortRelative", () => {
  const now = Date.parse("2026-01-10T12:00:00Z");
  it("formats compactly", () => {
    expect(shortRelative("2026-01-10T11:55:00Z", now)).toBe("5m ago");
    expect(shortRelative("2026-01-24T12:00:00Z", now)).toBe("in 14d");
    expect(shortRelative("2026-01-10T12:00:20Z", now)).toBe("now");
  });
});

describe("dotVariant", () => {
  it("picks a dot shape per state", () => {
    expect(dotVariant("running")).toBe("live");
    expect(dotVariant("hibernated")).toBe("hollow");
    expect(dotVariant("terminated")).toBe("closed");
    expect(dotVariant("ready")).toBe("solid");
  });
});

describe("metric formatting", () => {
  it("formats durations", () => {
    expect(formatDuration(850)).toBe("850ms");
    expect(formatDuration(4200)).toBe("4.2s");
    expect(formatDuration(12_400)).toBe("12s");
    expect(formatDuration(245_000)).toBe("4m 05s");
    expect(formatDuration(3_720_000)).toBe("1h 02m");
    expect(formatDuration(undefined)).toBe("—");
    expect(formatDuration(-1)).toBe("—");
    expect(formatSpan(273_600_000)).toBe("3d 04h");
    expect(formatSpan(4200)).toBe("4.2s");
  });

  it("formats AI credits, counts and percents", () => {
    expect(formatAic(0)).toBe("0");
    expect(formatAic(0.004)).toBe("<0.01");
    expect(formatAic(2.354)).toBe("2.35");
    expect(formatAic(11.43)).toBe("11.4");
    expect(formatAic(1240.2)).toBe("1,240");
    expect(formatCompact(950)).toBe("950");
    expect(formatCompact(4200)).toBe("4.2k");
    expect(formatCompact(4000)).toBe("4k");
    expect(formatCompact(181_400)).toBe("181k");
    expect(formatCompact(1_250_000)).toBe("1.2M");
    expect(formatPercent(0.004)).toBe("<1%");
    expect(formatPercent(0.456)).toBe("46%");
    expect(formatPercent(null)).toBe("—");
    expect(
      formatStatPair({
        count: 2,
        p50Ms: 9800,
        maxMs: 12_000,
      }),
    ).toBe("2× · p50 9.8s · max 12s");
    expect(
      formatStatPair({
        count: 0,
      }),
    ).toBe("—");
  });
});

describe("formatUsd", () => {
  it("formats dollar amounts", () => {
    expect(
      [
        0,
        0.004,
        0.0307,
        12.4,
        1240.4,
        undefined,
      ].map(formatUsd),
    ).toEqual([
      "$0",
      "<$0.01",
      "$0.03",
      "$12.40",
      "$1,240",
      "—",
    ]);
  });
});
