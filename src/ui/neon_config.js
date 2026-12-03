/**
 * NEXUS MC — Neon 3D backdrop configuration.
 *
 * Pure data + state module. It has no Three.js dependency, so the settings UI
 * can use it even while the renderer module is not loaded (classic theme).
 * Everything is local: parameters are persisted in localStorage and no asset
 * is ever fetched from the network.
 */

export const NEON_STORAGE_KEY = "nexus.neon.background";

/* Палитры (перенесены из neon3dpage.html). */
export const NEON_PALETTES = [
  {
    name: "Неон",
    ui: "#22d3ee",
    ui2: "#ff2ea6",
    bg: "#060312",
    fog: "#0a0620",
    colors: ["#ff2ea6", "#8b5cf6", "#22d3ee", "#5aa2ff"],
    key: "#ff2ea6",
    rim: "#22d3ee",
    fill: "#8b5cf6",
    nebula: ["#3b1d6e", "#0e3a5c", "#5c1440"],
    dust: "#9db8ff",
  },
  {
    name: "Аврора",
    ui: "#3dffb0",
    ui2: "#22d3ee",
    bg: "#02100d",
    fog: "#04201a",
    colors: ["#3dffb0", "#22d3ee", "#8aff5e", "#5aa2ff"],
    key: "#3dffb0",
    rim: "#22d3ee",
    fill: "#1f8f6f",
    nebula: ["#0c4a3a", "#0e3a5c", "#123a24"],
    dust: "#a8ffd9",
  },
  {
    name: "Магма",
    ui: "#ffb347",
    ui2: "#ff4d2e",
    bg: "#120404",
    fog: "#200a06",
    colors: ["#ff4d2e", "#ffb347", "#ff2ea6", "#ffd166"],
    key: "#ff6a3d",
    rim: "#ffb347",
    fill: "#a3241f",
    nebula: ["#5c1408", "#4a2a0c", "#3a0c2a"],
    dust: "#ffc9a8",
  },
  {
    name: "Лёд",
    ui: "#7cd6ff",
    ui2: "#5aa2ff",
    bg: "#030a14",
    fog: "#061426",
    colors: ["#7cd6ff", "#5aa2ff", "#d6f4ff", "#8b9fff"],
    key: "#7cd6ff",
    rim: "#5aa2ff",
    fill: "#2a4a8f",
    nebula: ["#0c2a5c", "#123a4a", "#1a2a6e"],
    dust: "#cfe8ff",
  },
  {
    name: "Кислота",
    ui: "#c8ff2e",
    ui2: "#3dffb0",
    bg: "#080f02",
    fog: "#101c06",
    colors: ["#c8ff2e", "#3dffb0", "#ffe14d", "#22d3ee"],
    key: "#c8ff2e",
    rim: "#3dffb0",
    fill: "#4a8f1f",
    nebula: ["#2a4a0c", "#0c3a2a", "#3a3a0c"],
    dust: "#e8ffb0",
  },
];

/* Палитры акцентов интерфейса. Не зависят от фона: «Авто» повторяет
 * текущую палитру атмосферы, остальные задают цвет элементов вручную. */
export const NEON_UI_PALETTES = [
  {
    name: "Авто",
    auto: true,
    ui: "",
    ui2: "",
    colors: [],
  },
  {
    name: "Неон",
    ui: "#22d3ee",
    ui2: "#ff2ea6",
    colors: ["#22d3ee", "#8b5cf6", "#ff2ea6"],
  },
  {
    name: "Аврора",
    ui: "#3dffb0",
    ui2: "#22d3ee",
    colors: ["#3dffb0", "#22d3ee", "#8aff5e"],
  },
  {
    name: "Магма",
    ui: "#ffb347",
    ui2: "#ff4d2e",
    colors: ["#ffb347", "#ff4d2e", "#ff2ea6"],
  },
  {
    name: "Лёд",
    ui: "#7cd6ff",
    ui2: "#5aa2ff",
    colors: ["#7cd6ff", "#5aa2ff", "#d6f4ff"],
  },
  {
    name: "Кислота",
    ui: "#c8ff2e",
    ui2: "#3dffb0",
    colors: ["#c8ff2e", "#3dffb0", "#ffe14d"],
  },
];

/* Параметры по умолчанию (перенесены без изменений). */
export const NEON_DEFAULTS = {
  count: 260,
  size: 0.62,
  speed: 1,
  sway: 0.7,
  spin: 1,
  depth: 1,
  wireframe: false,
  glass: 0.62,
  palette: 3,
  uiPalette: 0,
  bloom: 0.42,
  fog: 0.5,
  dust: 1200,
  dim: 0.15,
  fov: 58,
  drift: 0.4,
  parallax: 0.5,
  orbit: true,
  vignette: 0.6,
  grain: 0.3,
  aberration: 0.25,
  quality: "auto",
};

/* Готовые пресеты. */
export const NEON_PRESETS = [
  {
    name: "Поток",
    p: {
      palette: 0,
      count: 260,
      size: 1,
      speed: 1,
      sway: 0.7,
      spin: 1,
      depth: 1,
      wireframe: false,
      bloom: 1.1,
      fog: 0.5,
      dust: 1200,
      dim: 0.15,
      fov: 58,
      drift: 0.4,
      parallax: 0.5,
      vignette: 0.6,
      grain: 0.3,
      aberration: 0.25,
    },
  },
  {
    name: "Аврора",
    p: {
      palette: 1,
      count: 340,
      size: 0.8,
      speed: 0.6,
      sway: 1.2,
      spin: 0.7,
      depth: 1.3,
      wireframe: false,
      bloom: 1,
      fog: 0.65,
      dust: 2000,
      dim: 0.2,
      fov: 66,
      drift: 0.3,
      parallax: 0.6,
      vignette: 0.55,
      grain: 0.22,
      aberration: 0.18,
    },
  },
  {
    name: "Магма",
    p: {
      palette: 2,
      count: 200,
      size: 1.35,
      speed: 1.8,
      sway: 0.4,
      spin: 1.6,
      depth: 0.8,
      wireframe: false,
      bloom: 1.7,
      fog: 0.4,
      dust: 900,
      dim: 0.1,
      fov: 72,
      drift: 0.55,
      parallax: 0.45,
      vignette: 0.7,
      grain: 0.4,
      aberration: 0.45,
    },
  },
  {
    name: "Призрак",
    p: {
      palette: 3,
      count: 180,
      size: 1.5,
      speed: 0.45,
      sway: 0.5,
      spin: 0.5,
      depth: 1.1,
      wireframe: true,
      bloom: 1.35,
      fog: 0.72,
      dust: 700,
      dim: 0.3,
      fov: 48,
      drift: 0.25,
      parallax: 0.35,
      vignette: 0.78,
      grain: 0.45,
      aberration: 0.12,
    },
  },
];

const fInt = (v) => String(Math.round(v));
const fX = (v) => "×" + Number(v).toFixed(2);
const fPct = (v) => Math.round(v * 100) + "%";
const fDeg = (v) => Math.round(v) + "°";

/* Схема панели настроек (перенесена из neon3dpage.html). */
export const NEON_SECTIONS = [
  {
    title: "Интерфейс",
    items: [
      { k: "uiPalette", label: "Цвет элементов", type: "uiPalette" },
      {
        k: "glass",
        label: "Прозрачность стекла",
        type: "range",
        min: 0.15,
        max: 0.92,
        step: 0.01,
        fmt: fPct,
      },
    ],
  },
  {
    title: "Поток",
    items: [
      {
        k: "count",
        label: "Количество",
        type: "range",
        min: 40,
        max: 700,
        step: 10,
        fmt: fInt,
      },
      {
        k: "size",
        label: "Размер",
        type: "range",
        min: 0.3,
        max: 2.5,
        step: 0.01,
        fmt: fX,
      },
      {
        k: "speed",
        label: "Скорость",
        type: "range",
        min: 0,
        max: 3,
        step: 0.01,
        fmt: fX,
      },
      {
        k: "sway",
        label: "Покачивание",
        type: "range",
        min: 0,
        max: 2,
        step: 0.01,
        fmt: fPct,
      },
      {
        k: "spin",
        label: "Вращение",
        type: "range",
        min: 0,
        max: 2.5,
        step: 0.01,
        fmt: fX,
      },
      {
        k: "depth",
        label: "Глубина",
        type: "range",
        min: 0.2,
        max: 1.8,
        step: 0.01,
        fmt: fX,
      },
      { k: "wireframe", label: "Каркас", type: "toggle" },
    ],
  },
  {
    title: "Атмосфера",
    items: [
      { k: "palette", label: "Палитра", type: "palette" },
      {
        k: "bloom",
        label: "Свечение",
        type: "range",
        min: 0,
        max: 2.5,
        step: 0.01,
        fmt: fX,
      },
      {
        k: "fog",
        label: "Туман",
        type: "range",
        min: 0,
        max: 1,
        step: 0.01,
        fmt: fPct,
      },
      {
        k: "dust",
        label: "Пыль",
        type: "range",
        min: 0,
        max: 2500,
        step: 50,
        fmt: fInt,
      },
      {
        k: "dim",
        label: "Затемнение",
        type: "range",
        min: 0,
        max: 0.85,
        step: 0.01,
        fmt: fPct,
      },
    ],
  },
  {
    title: "Камера",
    items: [
      {
        k: "fov",
        label: "Обзор",
        type: "range",
        min: 35,
        max: 95,
        step: 1,
        fmt: fDeg,
      },
      {
        k: "drift",
        label: "Дрейф",
        type: "range",
        min: 0,
        max: 1,
        step: 0.01,
        fmt: fPct,
      },
      {
        k: "parallax",
        label: "Параллакс",
        type: "range",
        min: 0,
        max: 1,
        step: 0.01,
        fmt: fPct,
      },
      { k: "orbit", label: "Орбита мышью", type: "toggle" },
    ],
  },
  {
    title: "Кино",
    items: [
      {
        k: "vignette",
        label: "Виньетка",
        type: "range",
        min: 0,
        max: 1,
        step: 0.01,
        fmt: fPct,
      },
      {
        k: "grain",
        label: "Зерно",
        type: "range",
        min: 0,
        max: 1,
        step: 0.01,
        fmt: fPct,
      },
      {
        k: "aberration",
        label: "Аберрация",
        type: "range",
        min: 0,
        max: 1,
        step: 0.01,
        fmt: fPct,
      },
    ],
  },
  {
    title: "Система",
    items: [
      {
        k: "quality",
        label: "Качество",
        type: "segment",
        options: [
          ["auto", "Авто"],
          ["high", "Высокое"],
          ["eco", "Эко"],
        ],
      },
    ],
  },
];

export const NEON_RANGES = {
  palette: [0, NEON_PALETTES.length - 1],
  uiPalette: [0, NEON_UI_PALETTES.length - 1],
};
for (const section of NEON_SECTIONS) {
  for (const item of section.items) {
    if (item.type === "range") NEON_RANGES[item.k] = [item.min, item.max];
  }
}

const clamp = (value, min, max) => Math.min(max, Math.max(min, value));
const QUALITY = ["auto", "high", "eco"];
const BOOL_KEYS = new Set(["wireframe", "orbit"]);

function sanitizeValue(key, value) {
  const fallback = NEON_DEFAULTS[key];
  if (!(key in NEON_DEFAULTS)) return undefined;
  if (BOOL_KEYS.has(key)) {
    if (typeof value === "string") return value === "true" || value === "1";
    return Boolean(value);
  }
  if (key === "quality") {
    return QUALITY.includes(value) ? value : fallback;
  }
  const number = Number(value);
  if (!Number.isFinite(number)) return fallback;
  const range = NEON_RANGES[key];
  let next = range ? clamp(number, range[0], range[1]) : number;
  if (key === "count") next = Math.round(next / 10) * 10;
  if (key === "dust") next = Math.round(next / 50) * 50;
  if (key === "fov" || key === "palette" || key === "uiPalette") next = Math.round(next);
  return next;
}

export function sanitizeNeonParams(source) {
  const next = { ...NEON_DEFAULTS };
  if (!source || typeof source !== "object") return next;
  for (const key of Object.keys(NEON_DEFAULTS)) {
    if (!(key in source)) continue;
    const value = sanitizeValue(key, source[key]);
    if (value !== undefined) next[key] = value;
  }
  return next;
}

function loadParams() {
  try {
    const raw = localStorage.getItem(NEON_STORAGE_KEY);
    if (!raw) return { ...NEON_DEFAULTS };
    return sanitizeNeonParams(JSON.parse(raw));
  } catch (_) {
    return { ...NEON_DEFAULTS };
  }
}

let params = loadParams();
const listeners = new Set();

function notify() {
  const snapshot = { ...params };
  for (const listener of listeners) {
    try {
      listener(snapshot);
    } catch (error) {
      console.warn("Neon settings listener failed", error);
    }
  }
}

function persist() {
  try {
    localStorage.setItem(NEON_STORAGE_KEY, JSON.stringify(params));
  } catch (_) {
    /* storage may be unavailable; runtime state still works */
  }
}

export function getNeonParams() {
  return { ...params };
}

export function getNeonParam(key) {
  return params[key];
}

export function updateNeonParams(patch, options) {
  if (!patch || typeof patch !== "object") return getNeonParams();
  let changed = false;
  for (const key of Object.keys(NEON_DEFAULTS)) {
    if (!(key in patch)) continue;
    const value = sanitizeValue(key, patch[key]);
    if (value !== undefined && value !== params[key]) {
      params[key] = value;
      changed = true;
    }
  }
  if (changed) {
    if (!options || options.persist !== false) persist();
    notify();
  }
  return getNeonParams();
}

export function resetNeonParams() {
  params = { ...NEON_DEFAULTS };
  persist();
  notify();
  return getNeonParams();
}

export function applyNeonPreset(index) {
  const preset = NEON_PRESETS[Number(index)];
  if (!preset) return getNeonParams();
  params = sanitizeNeonParams({ ...params, ...preset.p });
  persist();
  notify();
  return getNeonParams();
}

export function randomizeNeonParams() {
  const rnd = (min, max) => min + Math.random() * (max - min);
  const round2 = (value) => Number(value.toFixed(2));
  params = sanitizeNeonParams({
    ...params,
    palette: Math.floor(rnd(0, NEON_PALETTES.length)),
    count: Math.round(rnd(120, 520) / 10) * 10,
    size: round2(rnd(0.6, 1.7)),
    speed: round2(rnd(0.4, 2)),
    sway: round2(rnd(0.1, 1.5)),
    spin: round2(rnd(0.2, 2)),
    depth: round2(rnd(0.5, 1.6)),
    bloom: round2(rnd(0.7, 1.9)),
    fog: round2(rnd(0.25, 0.8)),
    dust: Math.round(rnd(300, 2200) / 50) * 50,
    dim: round2(rnd(0, 0.35)),
    fov: Math.round(rnd(45, 80)),
    drift: round2(rnd(0.1, 0.7)),
    parallax: round2(rnd(0.2, 0.8)),
    vignette: round2(rnd(0.35, 0.8)),
    grain: round2(rnd(0.1, 0.55)),
    aberration: round2(rnd(0, 0.55)),
    wireframe: Math.random() < 0.15,
  });
  persist();
  notify();
  return getNeonParams();
}

export function subscribeNeonParams(listener) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Returns the preset index whose values exactly match the current params. */
export function activeNeonPreset() {
  for (let index = 0; index < NEON_PRESETS.length; index += 1) {
    const preset = NEON_PRESETS[index].p;
    let match = true;
    for (const key of Object.keys(preset)) {
      if (params[key] !== preset[key]) {
        match = false;
        break;
      }
    }
    if (match) return index;
  }
  return -1;
}

/** Прозрачность стеклянных поверхностей интерфейса Neon. */
export function applyNeonGlass(alpha) {
  const value = clamp(Number(alpha) || NEON_DEFAULTS.glass, 0.15, 0.92);
  const root = document.documentElement;
  root.style.setProperty("--neon-glass-alpha", String(value));
  root.style.setProperty(
    "--neon-glass-alpha-2",
    String(clamp(value + 0.1, 0, 1)),
  );
  root.style.setProperty(
    "--neon-glass-alpha-3",
    String(clamp(value + 0.16, 0, 1)),
  );
}

export function paletteGradient(palette, angle) {
  const colors = palette.colors;
  return `linear-gradient(${angle || "120deg"}, ${colors[0]}, ${colors[1]}, ${colors[2]})`;
}

function hexRgb(hex) {
  const value = parseInt(String(hex).replace("#", ""), 16);
  return [(value >> 16) & 255, (value >> 8) & 255, value & 255];
}

/** Accent pair for the interface palette; «Авто» delegates to the background. */
export function resolveNeonUiPalette(uiIndex, bgIndex) {
  const bg = NEON_PALETTES[bgIndex] || NEON_PALETTES[0];
  const ui = NEON_UI_PALETTES[uiIndex] || NEON_UI_PALETTES[0];
  if (ui.auto) {
    return {
      name: ui.name,
      auto: true,
      ui: bg.ui,
      ui2: bg.ui2,
      colors: [bg.ui, bg.colors[1], bg.ui2],
    };
  }
  return ui;
}

export function uiPaletteGradient(uiPalette, bgPalette, angle) {
  const palette = uiPalette || NEON_UI_PALETTES[0];
  const background = bgPalette || NEON_PALETTES[0];
  const colors = palette.auto
    ? [background.ui, background.colors[1], background.ui2]
    : palette.colors;
  return `linear-gradient(${angle || "120deg"}, ${colors[0]}, ${colors[1]}, ${colors[2]})`;
}

/** Applies the selected accent palette to the Neon interface variables. */
export function applyNeonUiColors(uiIndex, bgIndex) {
  const palette = resolveNeonUiPalette(uiIndex, bgIndex);
  const root = document.documentElement;
  const rgb = hexRgb(palette.ui);
  root.style.setProperty("--neon-accent", palette.ui);
  root.style.setProperty("--neon-accent-2", palette.ui2);
  root.style.setProperty("--neon-accent-rgb", rgb.join(", "));
  root.style.setProperty("--neon-accent-2-rgb", hexRgb(palette.ui2).join(", "));
  root.style.setProperty(
    "--neon-accent-dark",
    "#" +
      rgb
        .map((channel) =>
          Math.round(channel * 0.72)
            .toString(16)
            .padStart(2, "0"),
        )
        .join(""),
  );
}
