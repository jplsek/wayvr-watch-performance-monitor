#!/usr/bin/env node

const fs = require("fs");

const path = process.argv[2];
if (!path) {
  console.error(
    "Usage: analyze-wayvr-metrics.js /path/to/monado-metrics.pb",
  );
  process.exit(2);
}

const data = fs.readFileSync(path);

function varint(start, end) {
  let value = 0n;
  let shift = 0n;
  let pos = start;
  while (pos < end && shift <= 70n) {
    const byte = data[pos++];
    value |= BigInt(byte & 0x7f) << shift;
    if ((byte & 0x80) === 0) return { value, pos };
    shift += 7n;
  }
  throw new Error(`Invalid varint at byte ${start}`);
}

function fields(start, end) {
  const result = new Map();
  let pos = start;
  while (pos < end) {
    const key = varint(pos, end);
    pos = key.pos;
    const tag = Number(key.value >> 3n);
    const wire = Number(key.value & 7n);
    let value;

    if (wire === 0) {
      const decoded = varint(pos, end);
      value = decoded.value;
      pos = decoded.pos;
    } else if (wire === 1) {
      value = [pos, pos + 8];
      pos += 8;
    } else if (wire === 2) {
      const length = varint(pos, end);
      pos = length.pos;
      const valueEnd = pos + Number(length.value);
      value = [pos, valueEnd];
      pos = valueEnd;
    } else if (wire === 5) {
      value = [pos, pos + 4];
      pos += 4;
    } else {
      throw new Error(`Unsupported wire type ${wire} at byte ${pos}`);
    }

    result.set(tag, value);
  }
  return result;
}

const sessions = new Map();
let globalStart = Number.POSITIVE_INFINITY;
let globalEnd = 0;
let records = 0;

function session(id) {
  if (!sessions.has(id)) {
    sessions.set(id, {
      id,
      first: Number.POSITIVE_INFINITY,
      last: 0,
      sessionFrames: 0,
      used: 0,
      uniqueUsed: 0,
      lastUsedFrame: undefined,
      submittedBins: new Map(),
      uniqueUsedBins: new Map(),
      segments: [],
    });
  }
  return sessions.get(id);
}

function addEvent(id, time, kind, frameId) {
  if (!Number.isFinite(time) || time <= 0) return;

  const item = session(id);
  item.first = Math.min(item.first, time);
  item.last = Math.max(item.last, time);
  globalStart = Math.min(globalStart, time);
  globalEnd = Math.max(globalEnd, time);

  const bin = Math.floor(time / 5_000_000_000);
  if (kind === "session") {
    item.sessionFrames++;
    item.submittedBins.set(bin, (item.submittedBins.get(bin) ?? 0) + 1);
  } else {
    item.used++;
    if (item.lastUsedFrame !== frameId) {
      item.uniqueUsed++;
      item.lastUsedFrame = frameId;
      item.uniqueUsedBins.set(bin, (item.uniqueUsedBins.get(bin) ?? 0) + 1);
    }
  }

  let segment = item.segments[item.segments.length - 1];
  if (!segment || time - segment.last > 3_000_000_000) {
    segment = {
      first: time,
      last: time,
      sessionFrames: 0,
      used: 0,
      uniqueUsed: 0,
      lastUsedFrame: undefined,
    };
    item.segments.push(segment);
  }

  segment.last = Math.max(segment.last, time);
  if (kind === "session") {
    segment.sessionFrames++;
  } else {
    segment.used++;
    if (segment.lastUsedFrame !== frameId) {
      segment.uniqueUsed++;
      segment.lastUsedFrame = frameId;
    }
  }
}

let pos = 0;
while (pos < data.length) {
  const recordLength = varint(pos, data.length);
  pos = recordLength.pos;
  const recordEnd = pos + Number(recordLength.value);
  if (recordEnd > data.length) break;

  const outer = fields(pos, recordEnd);
  if (outer.has(2)) {
    const [start, end] = outer.get(2);
    const frame = fields(start, end);
    const id = Number(frame.get(1) ?? 0n);
    const frameId = Number(frame.get(2) ?? 0n);
    const time = Number(frame.get(12) ?? frame.get(9) ?? frame.get(6) ?? 0n);
    addEvent(id, time, "session", frameId);
  } else if (outer.has(3)) {
    const [start, end] = outer.get(3);
    const used = fields(start, end);
    const id = Number(used.get(1) ?? 0n);
    const frameId = Number(used.get(2) ?? 0n);
    const time = Number(used.get(4) ?? 0n);
    addEvent(id, time, "used", frameId);
  }

  records++;
  pos = recordEnd;
}

function seconds(ns) {
  return (ns / 1_000_000_000).toFixed(1);
}

function rates(bins) {
  const values = [...bins.entries()]
    .map(([bin, count]) => ({
      second: Number(seconds(bin * 5_000_000_000 - globalStart)),
      fps: Number((count / 5).toFixed(1)),
    }))
    .sort((a, b) => a.fps - b.fps);

  const percentile = (fraction) =>
    values.length === 0
      ? null
      : values[Math.floor((values.length - 1) * fraction)].fps;

  return {
    minimum: percentile(0),
    p10: percentile(0.1),
    median: percentile(0.5),
    p90: percentile(0.9),
    maximum: percentile(1),
    lowestWindows: values.slice(0, 8),
  };
}

const output = {
  file: path,
  bytes: data.length,
  records,
  durationSeconds: Number(seconds(globalEnd - globalStart)),
  sessions: [...sessions.values()]
    .sort((a, b) => a.id - b.id)
    .map((item) => ({
      id: item.id,
      firstSecond: Number(seconds(item.first - globalStart)),
      lastSecond: Number(seconds(item.last - globalStart)),
      durationSeconds: Number(seconds(item.last - item.first)),
      sessionFrames: item.sessionFrames,
      used: item.used,
      uniqueUsed: item.uniqueUsed,
      submittedFps5SecondWindows: rates(item.submittedBins),
      uniqueUsedFps5SecondWindows: rates(item.uniqueUsedBins),
      segments: item.segments.map((segment) => {
        const duration = (segment.last - segment.first) / 1_000_000_000;
        return {
          firstSecond: Number(seconds(segment.first - globalStart)),
          lastSecond: Number(seconds(segment.last - globalStart)),
          durationSeconds: Number(duration.toFixed(1)),
          submittedFps:
            duration > 0
              ? Number((segment.sessionFrames / duration).toFixed(1))
              : null,
          uniqueUsedFps:
            duration > 0
              ? Number((segment.uniqueUsed / duration).toFixed(1))
              : null,
        };
      }),
    })),
};

console.log(JSON.stringify(output, null, 2));
