// Draws the icon of RustySeek and writes rustyseek.ico next to this file:  node assets/icon.mjs
// A magnifier with a white ring and a green handle on a dark rounded square.
import { deflateSync } from 'node:zlib';
import { writeFileSync } from 'node:fs';

const SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256];
const BACKGROUND = [0x15, 0x17, 0x1d], EDGE = [0x3a, 0x3f, 0x4c], RING = [0xf4, 0xf5, 0xf9], HANDLE = [0x22, 0xe3, 0x8a];

/** Distances to the shapes in parts of the size; negative inside. */
const box = (x, y, half, radius) => {
  const [dx, dy] = [Math.abs(x - 0.5) - half + radius, Math.abs(y - 0.5) - half + radius];
  return Math.hypot(Math.max(dx, 0), Math.max(dy, 0)) + Math.min(Math.max(dx, dy), 0) - radius;
};
const ring = (x, y, center, radius, width) => Math.abs(Math.hypot(x - center, y - center) - radius) - width / 2;
const line = (x, y, from, to, width) => {
  const t = Math.min(1, Math.max(0, ((x - from) + (y - from)) / (2 * (to - from))));
  const at = from + (to - from) * t;
  return Math.hypot(x - at, y - at) - width / 2;
};

function draw(size) {
  // Small icons need thicker lines.
  const small = size <= 24;
  const [center, radius, width] = small ? [0.425, 0.25, 0.13] : [0.435, 0.2, 0.082];
  const [end, thick] = small ? [0.835, 0.16] : [0.765, 0.105];
  const start = center + (radius + width * 0.3) * Math.SQRT1_2;
  const pixels = Buffer.alloc(size * size * 4);
  for (let row = 0; row < size; row++) for (let column = 0; column < size; column++) {
    const [x, y] = [(column + 0.5) / size, (row + 0.5) / size];
    const cover = distance => Math.min(1, Math.max(0, 0.5 - distance * size));
    let color = [0, 0, 0], alpha = 0;
    const paint = (own, share) => {
      const total = share + alpha * (1 - share);
      if (total > 0) color = color.map((part, i) => (own[i] * share + part * alpha * (1 - share)) / total);
      alpha = total;
    };
    const square = box(x, y, 0.5 - 0.5 / size, 0.22);
    paint(EDGE, cover(square));
    paint(BACKGROUND, cover(square + Math.max(1, size / 96) / size));
    paint(HANDLE, cover(line(x, y, start, end, thick)));
    paint(RING, cover(ring(x, y, center, radius, width)));
    pixels.set([...color.map(Math.round), Math.round(alpha * 255)], (row * size + column) * 4);
  }
  return pixels;
}

const crcTable = Array.from({ length: 256 }, (_, n) => { for (let k = 0; k < 8; k++) n = n & 1 ? 0xedb88320 ^ (n >>> 1) : n >>> 1; return n >>> 0; });
const crc = bytes => ~bytes.reduce((sum, byte) => crcTable[(sum ^ byte) & 0xff] ^ (sum >>> 8), ~0) >>> 0;

function png(size, pixels) {
  const chunk = (name, data) => {
    const body = Buffer.concat([Buffer.from(name), data]), whole = Buffer.alloc(body.length + 8);
    whole.writeUInt32BE(data.length, 0); body.copy(whole, 4); whole.writeUInt32BE(crc(body), body.length + 4);
    return whole;
  };
  const header = Buffer.alloc(13);
  header.writeUInt32BE(size, 0); header.writeUInt32BE(size, 4); header.set([8, 6, 0, 0, 0], 8);
  const rows = Buffer.concat(Array.from({ length: size }, (_, row) => Buffer.concat([Buffer.from([0]), pixels.subarray(row * size * 4, (row + 1) * size * 4)])));
  return Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47, 13, 10, 26, 10]), chunk('IHDR', header), chunk('IDAT', deflateSync(rows, { level: 9 })), chunk('IEND', Buffer.alloc(0))]);
}

/** The older form, which every part of Windows can read: a header, the rows from below, and an empty mask. */
function bitmap(size, pixels) {
  const header = Buffer.alloc(40);
  header.writeUInt32LE(40, 0); header.writeInt32LE(size, 4); header.writeInt32LE(size * 2, 8); header.writeUInt16LE(1, 12); header.writeUInt16LE(32, 14);
  const body = Buffer.alloc(size * size * 4);
  for (let row = 0; row < size; row++) for (let column = 0; column < size; column++) {
    const [from, to] = [(row * size + column) * 4, ((size - 1 - row) * size + column) * 4];
    body.set([pixels[from + 2], pixels[from + 1], pixels[from], pixels[from + 3]], to);
  }
  return Buffer.concat([header, body, Buffer.alloc(Math.ceil(size / 32) * 4 * size)]);
}

const pictures = SIZES.map(size => ({ size, pixels: draw(size) }));
const files = pictures.map(({ size, pixels }) => (size >= 128 ? png : bitmap)(size, pixels));
const head = Buffer.alloc(6 + 16 * SIZES.length);
head.writeUInt16LE(1, 2); head.writeUInt16LE(SIZES.length, 4);
let at = head.length;
files.forEach((file, i) => {
  const entry = 6 + 16 * i;
  head.set([SIZES[i] % 256, SIZES[i] % 256, 0, 0, 1, 0, 32, 0], entry);
  head.writeUInt32LE(file.length, entry + 8); head.writeUInt32LE(at, entry + 12);
  at += file.length;
});
writeFileSync(new URL('rustyseek.ico', import.meta.url), Buffer.concat([head, ...files]));
if (process.argv[2]) pictures.forEach(({ size, pixels }) => writeFileSync(`${process.argv[2]}/icon${size}.png`, png(size, pixels)));
