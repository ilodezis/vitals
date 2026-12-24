// Enclosure for the bedroom climate station, generated as STL.
//
// Layout (looking at the front, the box hangs on a wall):
//   * Two bays side by side at the bottom: the SCD41 on the left, the ESP32-C3 on
//     the right. The sensor bay is closed by a partition and a roof, so the
//     ESP32's warm air cannot reach the sensor; a notch in the roof next to the
//     partition, open towards the lid, lets the wires drop in. A plug on the lid
//     fills the front of the notch when the lid is shut, leaving only the back
//     end where the wires pass.
//   * The SCD41 does not breathe through vents. Its metal cap pokes into a window
//     in the front lid, slightly recessed. A pusher on the back wall, tipped with
//     a foam pad, presses the board's back so its front face seals against the
//     lid around the window.
//   * The ESP32-C3 stands upright on a rib with its USB-C socket flush with the
//     bottom of the box, so the cable plugs in from outside. The wall around the
//     socket is thinned so the plug seats fully. The rib carries a stop above the
//     board's top edge, so pushing a plug in cannot slide the board up; a pulled
//     cable is taken by the bottom wall.
//   * Slots look the same on both side walls. The ESP32 bay and the space above
//     the roof work as a chimney: air comes in low on the right and leaves high
//     on both sides. The low slots on the left face the sealed sensor bay, so
//     they are blind recesses that only keep the two sides looking alike.
//   * No slots on the top face: dust would settle into them and fall onto the
//     boards, and the high side slots already let the warm air out.
//   * The Wi-Fi antenna sticker goes on the back wall above the bays.
//   * Two parts: the body (back and sides) and the lid, held by two 2.2 mm
//     countersunk self-tapping screws in opposite corners. The back is flat for
//     adhesive mounting strips.
//
// Assembly: plug the Dupont wires onto both boards; stick a foam pad on the
// pusher and foam tape on the rib; put the ESP32's USB socket into its opening at
// a slant and swing the board back onto the rib, under the stop; lay the SCD41
// in its frame on the lid; drop the wires into the roof notch, push them to its
// back end and lay them over the partition; close the lid, holding the SCD41 in
// its frame with a finger through the window (the frame is a loose fit and holds
// nothing on its own), and screw it down. The window goes bottom left: the screws
// also line up with the lid turned round, but then the pusher misses the sensor.
//
// Coordinates: x to the right, y up, z out of the wall towards the room. The back
// of the body lies at z = 0. All sizes are millimetres, measured with a caliper on
// the real modules. The STL files are not in these coordinates: each part is laid
// the way it prints, so the slicer needs no turning. The body stands on its back,
// the lid lies outer face down.

import Module from "manifold-3d";
import { writeFileSync, mkdirSync } from "node:fs";
import { parseArgs } from "node:util";
import { join } from "node:path";

const SEGMENTS = 64;

// --- Outer shell ---
const WIDTH = 50.0;
const HEIGHT = 66.0;
const DEPTH = 36.0; // body and lid together
const WALL = 2.0;
const LID_T = 2.0;
const CORNER_R = 5.0;
const BODY_D = DEPTH - LID_T; // the lid sits on the body's front rim

// --- SCD41 module (blue breakout board, header on the back) ---
const SCD_BOARD_W = 13.15; // across
const SCD_BOARD_L = 21.59; // along, from the pin end to the far end
const SCD_BOARD_T = 1.61;
const SCD_CAP_SIDE = 8.0; // metal cap
const SCD_BASE = 10.2; // green base under the cap
const SCD_BASE_FROM_END = 1.65; // far end of the board to the green base
const SCD_CAP_ABOVE_BOARD = 7.9 - SCD_BOARD_T; // cap top above the board's front face
const SCD_BEHIND_BOARD = 22.5 - 7.9; // header plus Dupont housing behind the board
const SCD_CAP_CENTER = SCD_BOARD_L - SCD_BASE_FROM_END - SCD_BASE / 2; // from the pin end
const SCD_FRONT_PARTS = 8.5; // pins, resistors and capacitor, from the pin end; stops short of the window
// The board's pin-end corner on the lid; the pins point up so the wires leave
// through the roof notch.
const SCD_X = 5.0;
const SCD_TOP = 5.0 + SCD_BOARD_L;

// --- SCD41 fit ---
const WINDOW = SCD_BASE + 2 * 0.6; // square opening around the green base
const WINDOW_CHAMFER = 1.0;
const CAP_RECESS = 0.8; // cap top sits this far below the outer surface
const CLEARANCE = 0.25; // gap between a board edge and its frame, per side
const FRAME_WALL = 1.2;
const FRAME_HEIGHT = 2.5; // above the board seat; the board itself is 1.61
const PARTS_RELIEF = 1.5; // pocket under the solder joints and SMD parts

// --- ESP32-C3 SuperMini ---
const C3_W = 17.6;
const C3_W_MAX = 17.78; // across the solder at the edge pins; used for clearances
const C3_L = 22.4;
const C3_PCB_T = 1.2;
const C3_TOTAL_BEHIND = 18.75 - 4.55; // header plus Dupont housing behind the board
const USB_W = 8.82;
const USB_H = 4.55 - C3_PCB_T; // socket height above the board
const USB_LEN = 7.3;
const USB_OVERHANG = 23.75 - C3_L; // how far the socket sticks out past the board edge
const USB_OFFSET = 13.55 - USB_W / 2 - C3_W / 2; // socket centre right of board centre
const USB_CLEARANCE = 0.3; // per side, around the socket in the bottom wall
const BOTTOM_SKIN = 1.2; // bottom wall thickness around the socket
const C3_X = 22.5; // left edge of the board
const C3_BOTTOM = BOTTOM_SKIN + 0.1; // board edge, so the socket face ends flush
const C3_BACK_Z = 24.2; // back face of the board; leaves room for the wires behind it
const TAPE = 1.0; // double-sided foam tape between the rib and the board, 0.8 to 1 mm
const STOP_GAP = 0.1; // between the board's top edge and the stop
const USB_X = C3_X + C3_W / 2 + USB_OFFSET;
const USB_Z = C3_BACK_Z + C3_PCB_T + USB_H / 2;
const RIB_W = 10.0; // fits between the two header rows

// --- Sensor bay: partition and roof ---
const PARTITION_X = 20.4;
const PARTITION_T = 1.6;
const BAY_TOP = 31.0; // underside of the roof
const ROOF_T = 1.6;
const NOTCH_W = 6.0; // wire notch in the roof, next to the partition
const NOTCH_BACK = 6.0; // the notch runs from this z to the lid
const PLUG_BACK = 14.0; // the lid's plug fills the notch from this z; the wires lie behind it
const PLUG_CLEARANCE = 0.3; // per side, between the plug and the notch

// --- Pusher that holds the SCD41 against the lid ---
const PUSHER = 6.0; // square
const PUSHER_PAD = 2.0; // foam pad on its tip: two layers of the same 1 mm foam tape
// How much the pad is pressed when the lid is shut, for 1 mm tape. Tape sold as
// 1 mm is often 0.8: the pad then still takes 0.4 mm, a quarter of its thickness.
const PUSHER_SQUEEZE = 0.8;

// --- Screws, lid lip, vents ---
const POST_R = 3.2;
const POST_INSET = WALL + POST_R;
const PILOT_R = 0.9; // for the 2.2 mm screws sold as "M2 self-tapping"
const PILOT_DEPTH = 12.0;
const SCREW_R = 1.4; // clearance hole in the lid, so the screw only bites the post
const SCREW_HEAD_R = 2.3; // countersunk head up to 4.6 mm
const LIP_CLEARANCE = 0.3;
const EDGE_CHAMFER = 0.4; // on the lid's outer edge, hides the first-layer flare
const LIP_T = 1.2;
const LIP_D = 3.0;
const VENT_H = 1.6;
const VENT_Z = [18.0, 30.0];
const VENTS_LOW = [8.0, 12.0, 16.0, 20.0]; // right wall open, left wall blind
const VENTS_HIGH = [44.0, 48.0, 52.0, 56.0]; // open on both side walls
const VENT_BLIND = 1.0; // depth of the blind slots

// --- Antenna sticker (back wall, above the bays) ---
const ANTENNA = [42.0, 12.0];
const ANTENNA_X = 4.0;
const ANTENNA_Y = 40.0;

const PETG_DENSITY = 1.27; // g/cm3; weights below assume a solid print, an upper bound

const manifold = await Module();
manifold.setup();
const { Manifold, CrossSection } = manifold;
const posts = [
  [POST_INSET, HEIGHT - POST_INSET],
  [WIDTH - POST_INSET, POST_INSET],
];
const seatZ = DEPTH - (CAP_RECESS + SCD_CAP_ABOVE_BOARD);
const pusherEnd = seatZ - SCD_BOARD_T - PUSHER_PAD + PUSHER_SQUEEZE;
const sensorX = SCD_X + SCD_BOARD_W / 2;
const sensorY = SCD_TOP - SCD_CAP_CENTER;
const boardTop = C3_BOTTOM + C3_L;

function layout() {
  return {
    shell: { w: WIDTH, h: HEIGHT, d: DEPTH, wall: WALL, lidT: LID_T, bodyD: BODY_D },
    scd: {
      x: SCD_X,
      top: SCD_TOP,
      w: SCD_BOARD_W,
      l: SCD_BOARD_L,
      t: SCD_BOARD_T,
      seatZ,
      cap: SCD_CAP_SIDE,
      base: SCD_BASE,
      capH: SCD_CAP_ABOVE_BOARD,
      capCenter: SCD_CAP_CENTER,
      behind: SCD_BEHIND_BOARD,
    },
    c3: {
      x: C3_X,
      bottom: C3_BOTTOM,
      w: C3_W,
      l: C3_L,
      t: C3_PCB_T,
      backZ: C3_BACK_Z,
      behind: C3_TOTAL_BEHIND,
      usbX: USB_X,
      usbZ: USB_Z,
      usbW: USB_W,
      usbH: USB_H,
      usbLen: USB_LEN,
      usbOver: USB_OVERHANG,
      tape: TAPE,
    },
    partition: { x: PARTITION_X, t: PARTITION_T, bayTop: BAY_TOP, roofT: ROOF_T, notchW: NOTCH_W },
    pusher: {
      x: sensorX,
      y: sensorY,
      size: PUSHER,
      end: pusherEnd,
      pad: PUSHER_PAD,
    },
    posts,
    antenna: { l: ANTENNA[0], w: ANTENNA[1], x: ANTENNA_X, y: ANTENNA_Y },
    screw: { r: SCREW_R, head: SCREW_HEAD_R, len: 10.0 },
  };
}

function box(x0, y0, z0, x1, y1, z1) {
  return Manifold.cube([x1 - x0, y1 - y0, z1 - z0]).translate([x0, y0, z0]);
}
function roundedRect(x0, y0, x1, y1, r) {
  return CrossSection.square([x1 - x0 - 2 * r, y1 - y0 - 2 * r])
    .translate([x0 + r, y0 + r])
    .offset(r, "Round", 2, SEGMENTS);
}
function slab(section, z0, z1) {
  return section.extrude(z1 - z0).translate([0, 0, z0]);
}
function cylinderZ(x, y, z0, z1, r, rTop = r) {
  return Manifold.cylinder(z1 - z0, r, rTop, SEGMENTS).translate([x, y, z0]);
}
function mount() {
  // Start with the board's pin-end corner at the origin, z pointing into the lid.
  const mountHeight = CAP_RECESS + SCD_CAP_ABOVE_BOARD; // inner face the board rests on
  const solid = box(
    -CLEARANCE - FRAME_WALL,
    -CLEARANCE - FRAME_WALL,
    0,
    SCD_BOARD_W + CLEARANCE + FRAME_WALL,
    SCD_BOARD_L + CLEARANCE + FRAME_WALL,
    mountHeight + FRAME_HEIGHT,
  );
  // Pocket the board drops into.
  let cut = box(
    -CLEARANCE,
    -CLEARANCE,
    mountHeight,
    SCD_BOARD_W + CLEARANCE,
    SCD_BOARD_L + CLEARANCE,
    mountHeight + FRAME_HEIGHT + 1,
  );
  // Relief under the pin end, where solder joints and SMD parts stick out.
  cut = cut.add(
    box(
      -CLEARANCE,
      -CLEARANCE,
      mountHeight - PARTS_RELIEF,
      SCD_BOARD_W + CLEARANCE,
      SCD_FRONT_PARTS,
      mountHeight + 1,
    ),
  );
  // Window for the cap and its green base, with a chamfer on the outside.
  const cx = SCD_BOARD_W / 2,
    cy = SCD_CAP_CENTER;
  cut = cut.add(box(cx - WINDOW / 2, cy - WINDOW / 2, -1, cx + WINDOW / 2, cy + WINDOW / 2, mountHeight + 1));
  const sideOut = WINDOW + 2 * WINDOW_CHAMFER + 1; // at z = -0.5
  const chamfer = Manifold.cylinder(WINDOW_CHAMFER + 0.5, sideOut / Math.SQRT2, WINDOW / Math.SQRT2, 4);
  cut = cut.add(chamfer.rotate([0, 0, 45]).translate([cx, cy, -0.5]));
  return [solid, cut];
}

function body() {
  const outline = slab(roundedRect(0, 0, WIDTH, HEIGHT, CORNER_R), 0, BODY_D);
  let shell = outline.subtract(
    slab(roundedRect(WALL, WALL, WIDTH - WALL, HEIGHT - WALL, CORNER_R - WALL), WALL, BODY_D + 1),
  );

  for (const [x, y] of posts) {
    shell = shell.add(cylinderZ(x, y, WALL, BODY_D, POST_R));
    // Tie the post into the corner so no thin gap is left behind it.
    const cx = x < WIDTH / 2 ? 0 : WIDTH;
    const cy = y < HEIGHT / 2 ? 0 : HEIGHT;
    shell = shell.add(
      box(Math.min(cx, x), Math.min(cy, y), WALL, Math.max(cx, x), Math.max(cy, y), BODY_D).intersect(
        outline,
      ),
    );
    shell = shell.subtract(cylinderZ(x, y, BODY_D - PILOT_DEPTH, BODY_D + 1, PILOT_R));
  }
  // Partition and roof of the sensor bay. Where the lid's lip comes down along
  // the walls, their front edges step back out of its way.
  const lipZ = BODY_D - LIP_D - 0.2;
  const lipIn = WALL + LIP_CLEARANCE + LIP_T + 0.2;
  const px0 = PARTITION_X,
    px1 = PARTITION_X + PARTITION_T;
  const roofTop = BAY_TOP + ROOF_T;
  shell = shell.add(box(px0, WALL, WALL, px1, roofTop, lipZ));
  shell = shell.add(box(px0, lipIn, lipZ, px1, roofTop, BODY_D - 0.3));
  shell = shell.add(box(WALL, BAY_TOP, WALL, px1, roofTop, lipZ));
  shell = shell.add(box(lipIn, BAY_TOP, lipZ, px1, roofTop, BODY_D - 0.3));
  shell = shell.subtract(box(px0 - NOTCH_W, BAY_TOP - 1, NOTCH_BACK, px0, roofTop + 1, BODY_D + 1));

  // Pusher behind the SCD41's sensor; its pad presses the board onto the lid.
  shell = shell.add(
    box(
      sensorX - PUSHER / 2,
      sensorY - PUSHER / 2,
      WALL,
      sensorX + PUSHER / 2,
      sensorY + PUSHER / 2,
      pusherEnd,
    ),
  );

  // Rib the ESP32 rests on, between its two header rows, ending in a stop
  // above the board's top edge so pushing a plug in cannot slide it up.
  const ribX = C3_X + C3_W / 2;
  const rx0 = ribX - RIB_W / 2,
    rx1 = ribX + RIB_W / 2;
  shell = shell.add(box(rx0, C3_BOTTOM + 5, WALL, rx1, boardTop + STOP_GAP + 3, C3_BACK_Z - TAPE));
  shell = shell.add(box(rx0, boardTop + STOP_GAP, WALL, rx1, boardTop + STOP_GAP + 3, C3_BACK_Z + C3_PCB_T));

  // USB-C opening, with the wall thinned around it so the plug seats fully.
  // The thinned pocket reaches behind the board too, so the header plastic
  // clears the floor wherever along the edge the headers sit.
  shell = shell.subtract(
    box(C3_X - 0.5, BOTTOM_SKIN, C3_BACK_Z - 3.0, C3_X + C3_W_MAX + 0.5, WALL + 1, USB_Z + USB_H / 2 + 0.4),
  );
  const ow = USB_W + 2 * USB_CLEARANCE,
    oh = USB_H + 2 * USB_CLEARANCE;
  const opening = roundedRect(USB_X - ow / 2, USB_Z - oh / 2, USB_X + ow / 2, USB_Z + oh / 2, oh / 2 - 0.01);
  shell = shell.subtract(
    opening
      .extrude(WALL + 2)
      .rotate([90, 0, 0])
      .translate([0, WALL + 1, 0]),
  );

  for (const y of [...VENTS_LOW, ...VENTS_HIGH]) {
    const depth = VENTS_LOW.includes(y) ? VENT_BLIND : WALL + 1;
    shell = shell.subtract(box(-1, y, VENT_Z[0], depth, y + VENT_H, VENT_Z[1]));
    shell = shell.subtract(box(WIDTH - WALL - 1, y, VENT_Z[0], WIDTH + 1, y + VENT_H, VENT_Z[1]));
  }
  return shell;
}

function lid() {
  const full = roundedRect(0, 0, WIDTH, HEIGHT, CORNER_R);
  const c = EDGE_CHAMFER;
  const inset = roundedRect(c, c, WIDTH - c, HEIGHT - c, CORNER_R - c);
  let part = slab(full, BODY_D, DEPTH - c);
  part = part.add(Manifold.hull([slab(full, DEPTH - c - 0.01, DEPTH - c), slab(inset, DEPTH - 0.01, DEPTH)]));

  // Lip that keys the lid into the body's opening.
  const o = WALL + LIP_CLEARANCE;
  let lip = slab(roundedRect(o, o, WIDTH - o, HEIGHT - o, CORNER_R - o), BODY_D - LIP_D, BODY_D);
  const i = o + LIP_T;
  lip = lip.subtract(
    slab(roundedRect(i, i, WIDTH - i, HEIGHT - i, CORNER_R - i), BODY_D - LIP_D - 1, BODY_D + 1),
  );
  for (const [x, y] of posts) {
    const reach = POST_R + 0.6;
    const left = x < WIDTH / 2,
      low = y < HEIGHT / 2;
    lip = lip.subtract(
      box(
        left ? 0 : x - reach,
        low ? 0 : y - reach,
        BODY_D - LIP_D - 1,
        left ? x + reach : WIDTH,
        low ? y + reach : HEIGHT,
        BODY_D + 1,
      ),
    );
  }
  part = part.add(lip);

  // The SCD41 mount, flipped so its pins point up and its face points out.
  const [solid, cut] = mount();

  const place = (m) => m.rotate([180, 0, 0]).translate([SCD_X, SCD_TOP, DEPTH]);

  part = part.add(place(solid)).subtract(place(cut));

  // Tie the SCD41 frame to the lip where they run close, so no thin slit is
  // left between them for the slicer to choke on.
  const fx0 = SCD_X - CLEARANCE - FRAME_WALL;
  const fy0 = SCD_TOP - SCD_BOARD_L - CLEARANCE - FRAME_WALL;
  const fx1 = SCD_X + SCD_BOARD_W + CLEARANCE + FRAME_WALL;
  const fy1 = SCD_TOP + CLEARANCE + FRAME_WALL;
  const lipInner = o + LIP_T;
  if (fx0 - lipInner < 1.0) {
    part = part.add(box(lipInner - 0.3, fy0, BODY_D - LIP_D, fx0 + 0.3, fy1, BODY_D));
  }
  if (fy0 - lipInner < 1.0) {
    part = part.add(box(fx0, lipInner - 0.3, BODY_D - LIP_D, fx1, fy0 + 0.3, BODY_D));
  }

  // Plug for the front of the roof notch. It reaches past the roof on both
  // faces, so it still closes the notch if the lid sits slightly off.
  const nx0 = PARTITION_X - NOTCH_W,
    nx1 = PARTITION_X;
  part = part.add(
    box(nx0 + PLUG_CLEARANCE, BAY_TOP - 1.4, PLUG_BACK, nx1 - PLUG_CLEARANCE, BAY_TOP + ROOF_T + 1.4, BODY_D),
  );

  for (const [x, y] of posts) {
    part = part.subtract(cylinderZ(x, y, BODY_D - 1, DEPTH + 1, SCREW_R));
    part = part.subtract(
      cylinderZ(x, y, DEPTH - (SCREW_HEAD_R - SCREW_R), DEPTH + 0.01, SCREW_R, SCREW_HEAD_R),
    );
  }
  return part;
}

function boughtParts() {
  const usb = roundedRect(
    USB_X - USB_W / 2,
    USB_Z - USB_H / 2,
    USB_X + USB_W / 2,
    USB_Z + USB_H / 2,
    USB_H / 2 - 0.05,
  )
    .extrude(USB_LEN)
    .rotate([90, 0, 0])
    .translate([0, C3_BOTTOM - USB_OVERHANG + USB_LEN, 0]);
  const cx = sensorX,
    cy = sensorY;
  const parts = {
    "ESP32 board": box(C3_X, C3_BOTTOM, C3_BACK_Z, C3_X + C3_W_MAX, boardTop, C3_BACK_Z + C3_PCB_T),
    "ESP32 USB socket": usb,
    "SCD41 board": box(
      SCD_X,
      SCD_TOP - SCD_BOARD_L,
      seatZ - SCD_BOARD_T,
      SCD_X + SCD_BOARD_W,
      SCD_TOP,
      seatZ,
    ),
    "SCD41 green base": box(
      cx - SCD_BASE / 2,
      cy - SCD_BASE / 2,
      seatZ,
      cx + SCD_BASE / 2,
      cy + SCD_BASE / 2,
      seatZ + 0.8,
    ),
    "SCD41 cap": box(
      cx - SCD_CAP_SIDE / 2,
      cy - SCD_CAP_SIDE / 2,
      seatZ,
      cx + SCD_CAP_SIDE / 2,
      cy + SCD_CAP_SIDE / 2,
      seatZ + SCD_CAP_ABOVE_BOARD,
    ),
    "SCD41 header and Dupont housing": box(
      cx - 5.1,
      SCD_TOP - 2.9,
      seatZ - SCD_BOARD_T - SCD_BEHIND_BOARD,
      cx + 5.1,
      SCD_TOP - 0.3,
      seatZ - SCD_BOARD_T,
    ),
  };
  // The eight pins can sit flush with either end of the board. Check both extremes.
  for (const y of [C3_BOTTOM, boardTop - 20.32]) {
    for (const x of [C3_X, C3_X + C3_W_MAX - 2.54]) {
      parts[`ESP32 header at (${x}, ${y})`] = box(x, y, C3_BACK_Z - 2.5, x + 2.54, y + 20.32, C3_BACK_Z);
    }
    parts[`ESP32 Dupont housing at y=${y}`] = box(
      C3_X,
      y + 2.54,
      C3_BACK_Z - C3_TOTAL_BEHIND,
      C3_X + 2.6,
      y + 2.54 + 10.2,
      C3_BACK_Z,
    );
  }
  return parts;
}

function checkFit(parts) {
  const problems = [];
  const check = (label, a, b) => {
    const volume = a.intersect(b).volume();
    if (!Number.isFinite(volume) || volume > 0.01)
      problems.push(`${label} overlap by ${volume.toFixed(2)} mm³`);
  };
  for (const [name, solid] of Object.entries(boughtParts())) {
    for (const [partName, part] of Object.entries(parts)) check(name + " and " + partName, part, solid);
  }
  check("Lid and body", parts.body, parts.lid);
  if (SCD_CAP_CENTER - WINDOW / 2 - SCD_FRONT_PARTS < 0.5)
    problems.push("The parts pocket under the SCD41 runs into its window");
  if (problems.length) throw new Error("Fit check failed\n" + problems.join("\n"));
  console.log("Fit check passed");
}

function printPose(name, part) {
  const oriented = name === "lid" ? part.rotate([180, 0, 0]) : part;
  return oriented.translate(oriented.boundingBox().min.map((v) => -v));
}

function stl(part) {
  const { triVerts, vertProperties, numProp } = part.getMesh();
  const triangles = triVerts.length / 3;
  const file = Buffer.alloc(84 + triangles * 50);
  file.writeUInt32LE(triangles, 80);
  const vertex = (i) => vertProperties.subarray(i * numProp, i * numProp + 3);
  for (let i = 0; i < triangles; i++) {
    const a = vertex(triVerts[3 * i]),
      b = vertex(triVerts[3 * i + 1]),
      c = vertex(triVerts[3 * i + 2]);
    const [x, y, z] = b.map((v, j) => v - a[j]);
    const [u, v, w] = c.map((n, j) => n - a[j]);
    const normal = [y * w - z * v, z * u - x * w, x * v - y * u];
    const length = Math.hypot(...normal) || 1;
    const values = [...normal.map((n) => n / length), ...a, ...b, ...c];
    values.forEach((n, j) => file.writeFloatLE(n, 84 + 50 * i + 4 * j));
  }
  return file;
}

function previewMesh(part) {
  const { vertProperties, triVerts, numProp } = part.getMesh();
  if (numProp !== 3) throw new Error("Expected xyz vertices");
  const encode = (arr) => Buffer.from(arr.buffer, arr.byteOffset, arr.byteLength).toString("base64");
  return { pos: encode(vertProperties), idx: encode(triVerts) };
}

const {
  values: { preview, out },
} = parseArgs({
  options: {
    preview: { type: "string" },
    out: { type: "string", default: join(import.meta.dirname, "out") },
  },
});
const parts = { body: body(), lid: lid() };
checkFit(parts);
mkdirSync(out, { recursive: true });
const info = {},
  meshes = {};
for (const [name, part] of Object.entries(parts)) {
  const { min, max } = part.boundingBox();
  const size = max.map((v, i) => Number((v - min[i]).toFixed(1)));
  const grams = Number(((part.volume() / 1000) * PETG_DENSITY).toFixed(1));
  info[name] = { size, grams };
  console.log(`${name}: ${size.join(" x ")} mm, ${grams} g PETG if solid, genus ${part.genus()}`);
  writeFileSync(join(out, name + ".stl"), stl(printPose(name, part)));
  if (preview) meshes[name] = previewMesh(part);
}
if (preview) writeFileSync(preview, JSON.stringify({ layout: layout(), info, meshes }));
