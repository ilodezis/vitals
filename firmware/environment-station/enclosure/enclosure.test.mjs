import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

// Measure the actual binary STL in print orientation. The triangulation can
// change between geometry library builds without changing the part.
function measure(file) {
  const data = readFileSync(file);
  const triangles = data.readUInt32LE(80);
  assert.equal(data.length, 84 + triangles * 50);
  const min = [Infinity, Infinity, Infinity];
  const max = [-Infinity, -Infinity, -Infinity];
  let volume = 0;
  for (let offset = 84; offset < data.length; offset += 50) {
    const [a, b, c] = [12, 24, 36].map((start) =>
      [0, 1, 2].map((axis) => {
        const value = data.readFloatLE(offset + start + axis * 4);
        min[axis] = Math.min(min[axis], value);
        max[axis] = Math.max(max[axis], value);
        return value;
      }),
    );
    volume +=
      (a[0] * (b[1] * c[2] - b[2] * c[1]) +
        a[1] * (b[2] * c[0] - b[0] * c[2]) +
        a[2] * (b[0] * c[1] - b[1] * c[0])) /
      6;
  }
  return { triangles, min, max, volume };
}

test("the printable parts and the assembled preview match the measured enclosure", (t) => {
  const out = mkdtempSync(join(tmpdir(), "vitals-enclosure-"));
  t.after(() => rmSync(out, { recursive: true, force: true }));
  const preview = join(out, "preview.json");
  execFileSync(process.execPath, [
    join(import.meta.dirname, "enclosure.mjs"),
    "--out",
    out,
    "--preview",
    preview,
  ]);
  const { layout, info, meshes } = JSON.parse(readFileSync(preview, "utf8"));
  assert.deepEqual(layout.shell, { w: 50, h: 66, d: 36, wall: 2, lidT: 2, bodyD: 34 });
  for (const [name, depth, grams, volume] of [
    ["body", 34, 37.1, 29247.958],
    ["lid", 22, 11.1, 8747.884],
  ]) {
    const stl = measure(join(out, name + ".stl"));
    assert.deepEqual(stl.min, [0, 0, 0]);
    assert.deepEqual(stl.max, [50, 66, depth]);
    assert.ok(Math.abs(stl.volume - volume) < 0.01, name + " volume");
    assert.deepEqual(info[name], { size: stl.max, grams });
    const positions = Buffer.from(meshes[name].pos, "base64");
    const indices = Buffer.from(meshes[name].idx, "base64");
    assert.equal(positions.length % 12, 0);
    assert.equal(indices.length, stl.triangles * 12);
    for (let i = 0; i < indices.length; i += 4) {
      assert.ok(indices.readUInt32LE(i) < positions.length / 12);
    }
  }
});
