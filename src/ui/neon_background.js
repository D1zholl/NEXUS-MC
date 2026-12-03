/**
 * NEXUS MC — Neon 3D backdrop.
 *
 * Full port of the standalone `neon3dpage.html` scene: instanced neons cubes,
 * dust, stars, nebulas, light columns, bloom + film post-processing, palettes
 * and live parameters. Everything is local — Three.js and its addons are
 * vendored under `vendor/three`, so no network request is ever made.
 *
 * The module is loaded through a dynamic import from the page only while the
 * `neon` theme is active.
 */

import * as THREE from "three";
import { EffectComposer } from "three/addons/postprocessing/EffectComposer.js";
import { RenderPass } from "three/addons/postprocessing/RenderPass.js";
import { UnrealBloomPass } from "three/addons/postprocessing/UnrealBloomPass.js";
import { ShaderPass } from "three/addons/postprocessing/ShaderPass.js";
import { OutputPass } from "three/addons/postprocessing/OutputPass.js";
import { RoomEnvironment } from "three/addons/environments/RoomEnvironment.js";
import { mergeGeometries } from "three/addons/utils/BufferGeometryUtils.js";
import {
  NEON_PALETTES,
  NEON_DEFAULTS,
  applyNeonGlass,
  applyNeonUiColors,
  getNeonParams,
  subscribeNeonParams,
} from "./neon_config.js";

let canvas = document.getElementById("neonBackdrop");
const fallback = document.getElementById("neonFallback");

const TAU = Math.PI * 2;
const clamp = (value, min, max) => Math.min(max, Math.max(min, value));
const rand = (a, b) => (b === undefined ? Math.random() * a : a + Math.random() * (b - a));
const smooth = (edge0, edge1, value) => {
  const x = clamp((value - edge0) / (edge1 - edge0), 0, 1);
  return x * x * (3 - 2 * x);
};

/* ---------- state ---------- */
let params = { ...NEON_DEFAULTS };
let renderer = null;
let scene = null;
let camera = null;
let composer = null;
let bloomPass = null;
let filmPass = null;

let coreInst = null;
let frameInst = null;
let coreGeo = null;
let frameGeo = null;
let coreMat = null;
let dustPts = null;
let dustGeo = null;
let stars = null;
let ambLight = null;
let keyLight = null;
let rimLight = null;
let orbA = null;
let orbB = null;

const cubes = [];
const nebulas = [];
const glowCols = [];
const resources = [];

const MAX = 700;
const MAXP = 2500;
const DZ = 14;

let dustX = null;
let dustZ = null;
let dustY = null;
let dustV = null;
let dustP = null;
let dustColT = null;

let running = false;
let userPaused = false;
let hidden = typeof document !== "undefined" && document.hidden;
let reduced = false;
let raf = 0;
let unsubscribe = null;
let motionQuery = null;

let autoDpr = Math.min(window.devicePixelRatio || 1, 2);
let interacting = false;
let lastInteract = 0;
let lastAdapt = 0;
let t = 0;
let lastT = 0;
let fpsFrames = 0;
let fpsAcc = 0;
let fps = 60;
let introK = 0;
let ptx = 0;
let pty = 0;
let pxs = 0;
let pys = 0;

const orbit = {
  azimuth: 0,
  polar: Math.PI * 0.5,
  distance: 32,
};
const drag = { active: false, moved: false, x: 0, y: 0 };
const ORBIT_AZIMUTH = 0.35;
const POLAR_MIN = Math.PI * 0.42;
const POLAR_MAX = Math.PI * 0.58;

const camOffset = new THREE.Vector3();
const camStart = new THREE.Vector3(0, -4, 52);
const camBase = new THREE.Vector3();
const lookTarget = new THREE.Vector3();
const center = new THREE.Vector3(0, 0, 0);
const _m = new THREE.Matrix4();
const _q = new THREE.Quaternion();
const _e = new THREE.Euler();
const _p = new THREE.Vector3();
const _s = new THREE.Vector3();
const _c = new THREE.Color();

/* ---------- helpers ---------- */
function track(resource) {
  resources.push(resource);
  return resource;
}

function disposeResources() {
  for (const resource of resources) {
    try {
      resource.dispose?.();
    } catch (_) {
      /* already disposed */
    }
  }
  resources.length = 0;
}

function radialTex(size, stops) {
  const source = document.createElement("canvas");
  source.width = source.height = size;
  const context = source.getContext("2d");
  const gradient = context.createRadialGradient(size / 2, size / 2, 0, size / 2, size / 2, size / 2);
  stops.forEach(([offset, alpha]) => gradient.addColorStop(offset, `rgba(255,255,255,${alpha})`));
  context.fillStyle = gradient;
  context.fillRect(0, 0, size, size);
  const texture = new THREE.CanvasTexture(source);
  texture.colorSpace = THREE.SRGBColorSpace;
  return track(texture);
}

function frameGeometry(thickness = 0.07) {
  const half = 0.5;
  const length = 1 + thickness;
  const parts = [];
  for (const a of [-half, half]) {
    for (const b of [-half, half]) {
      const geometry = new THREE.BoxGeometry(length, thickness, thickness);
      geometry.translate(0, a, b);
      parts.push(geometry);
    }
  }
  for (const a of [-half, half]) {
    for (const b of [-half, half]) {
      const geometry = new THREE.BoxGeometry(thickness, length, thickness);
      geometry.translate(a, 0, b);
      parts.push(geometry);
    }
  }
  for (const a of [-half, half]) {
    for (const b of [-half, half]) {
      const geometry = new THREE.BoxGeometry(thickness, thickness, length);
      geometry.translate(a, b, 0);
      parts.push(geometry);
    }
  }
  const geometry = mergeGeometries(parts);
  parts.forEach((part) => part.dispose());
  return geometry;
}

function sampleStops(stops, ratio, out) {
  const x = clamp(ratio, 0, 1) * (stops.length - 1);
  const index = Math.min(Math.floor(x), stops.length - 2);
  return out.copy(stops[index]).lerp(stops[index + 1], x - index);
}

/* ---------- renderer ---------- */
function initThree() {
  renderer = new THREE.WebGLRenderer({
    canvas,
    antialias: true,
    powerPreference: "high-performance",
  });
  renderer.toneMapping = THREE.ACESFilmicToneMapping;
  renderer.toneMappingExposure = 1.15;
  renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
  renderer.setSize(window.innerWidth, window.innerHeight, false);

  const palette = NEON_PALETTES[params.palette] || NEON_PALETTES[0];
  scene = new THREE.Scene();
  scene.background = new THREE.Color(palette.bg);
  scene.fog = new THREE.FogExp2(palette.fog, params.fog * 0.028);

  camera = new THREE.PerspectiveCamera(params.fov, window.innerWidth / Math.max(1, window.innerHeight), 0.1, 500);
  camera.position.copy(camStart);

  const pmrem = new THREE.PMREMGenerator(renderer);
  const room = new RoomEnvironment();
  const environment = pmrem.fromScene(room, 0.04);
  room.traverse((object) => {
    try {
      object.geometry?.dispose();
      const material = object.material;
      if (Array.isArray(material)) material.forEach((entry) => entry.dispose?.());
      else material?.dispose?.();
    } catch (_) {
      /* environment cleanup is best-effort */
    }
  });
  pmrem.dispose();
  scene.environment = environment.texture;
  track(environment);

  composer = new EffectComposer(renderer);
  composer.addPass(new RenderPass(scene, camera));
  bloomPass = new UnrealBloomPass(
    new THREE.Vector2(window.innerWidth, window.innerHeight),
    params.bloom,
    0.6,
    0.14,
  );
  composer.addPass(bloomPass);
  composer.addPass(new OutputPass());
  filmPass = new ShaderPass({
    uniforms: {
      tDiffuse: { value: null },
      uTime: { value: 0 },
      uVig: { value: params.vignette },
      uGrain: { value: params.grain },
      uAber: { value: params.aberration },
      uDim: { value: params.dim },
    },
    vertexShader: `varying vec2 vUv; void main(){ vUv = uv; gl_Position = projectionMatrix * modelViewMatrix * vec4(position,1.0); }`,
    fragmentShader: `
      uniform sampler2D tDiffuse; uniform float uTime,uVig,uGrain,uAber,uDim;
      varying vec2 vUv;
      float hash(vec2 p){ return fract(sin(dot(p, vec2(12.9898,78.233))) * 43758.5453); }
      void main(){
        vec2 d = vUv - 0.5; float r2 = dot(d,d);
        vec2 off = d * r2 * uAber * 0.05;
        vec3 col;
        col.r = texture2D(tDiffuse, vUv + off).r;
        col.g = texture2D(tDiffuse, vUv).g;
        col.b = texture2D(tDiffuse, vUv - off).b;
        col *= 1.0 - uVig * smoothstep(0.10, 0.62, r2);
        col *= 1.0 - uDim;
        float n = hash(vUv * vec2(1234.5,987.6) + mod(uTime,10.0) * vec2(17.0,29.0));
        col += (n - 0.5) * uGrain * 0.11;
        gl_FragColor = vec4(max(col, 0.0), 1.0);
      }`,
  });
  composer.addPass(filmPass);
}

/* ---------- scene ---------- */
function buildScene() {
  const soft = radialTex(128, [
    [0, 1],
    [0.25, 0.55],
    [0.6, 0.12],
    [1, 0],
  ]);
  const dot = radialTex(64, [
    [0, 1],
    [0.3, 0.8],
    [0.5, 0.15],
    [1, 0],
  ]);

  ambLight = new THREE.AmbientLight(0x8b5cf6, 0.55);
  keyLight = new THREE.DirectionalLight(0xff2ea6, 2.1);
  keyLight.position.set(7, 9, 8);
  rimLight = new THREE.DirectionalLight(0x22d3ee, 1.7);
  rimLight.position.set(-9, -6, -5);
  orbA = new THREE.PointLight(0xff2ea6, 90, 70, 2);
  orbB = new THREE.PointLight(0x22d3ee, 90, 70, 2);
  scene.add(ambLight, keyLight, rimLight, orbA, orbB);

  coreGeo = track(new THREE.BoxGeometry(0.9, 0.9, 0.9));
  frameGeo = track(frameGeometry());
  coreMat = track(
    new THREE.MeshStandardMaterial({
      color: 0xffffff,
      metalness: 0.86,
      roughness: 0.27,
      envMapIntensity: 0.75,
      emissive: 0x8b5cf6,
      emissiveIntensity: 0.3,
    }),
  );
  coreInst = new THREE.InstancedMesh(coreGeo, coreMat, MAX);
  frameInst = new THREE.InstancedMesh(
    frameGeo,
    track(new THREE.MeshBasicMaterial({ toneMapped: false })),
    MAX,
  );
  coreInst.frustumCulled = false;
  frameInst.frustumCulled = false;
  coreInst.instanceMatrix.setUsage(THREE.DynamicDrawUsage);
  frameInst.instanceMatrix.setUsage(THREE.DynamicDrawUsage);
  scene.add(coreInst, frameInst);

  for (let index = 0; index < MAX; index += 1) {
    const big = Math.random() < 0.12;
    cubes.push({
      nx: rand(-1, 1),
      nz: rand(-1, 1),
      y: rand(-24, 24),
      v: rand(3, 9) * (big ? 0.75 : 1),
      s: (0.35 + Math.pow(Math.random(), 1.7) * 1.1) * (big ? 2.1 : 1),
      rx: rand(-0.8, 0.8),
      ry: rand(-0.8, 0.8),
      rz: rand(-0.8, 0.8),
      sf: rand(0.25, 0.8),
      sp: rand(TAU),
      sa: rand(0.02, 0.09),
      pp: rand(TAU),
      colT: Math.random(),
      col: new THREE.Color(),
      coreCol: new THREE.Color(),
    });
  }

  dustX = new Float32Array(MAXP);
  dustZ = new Float32Array(MAXP);
  dustY = new Float32Array(MAXP);
  dustV = new Float32Array(MAXP);
  dustP = new Float32Array(MAXP);
  dustColT = new Float32Array(MAXP);
  const dustPositions = new Float32Array(MAXP * 3);
  const dustColors = new Float32Array(MAXP * 3);
  for (let index = 0; index < MAXP; index += 1) {
    dustX[index] = rand(-1, 1);
    dustZ[index] = rand(-1, 1);
    dustY[index] = rand(-26, 26);
    dustV[index] = rand(1.2, 4.5);
    dustP[index] = rand(TAU);
    dustColT[index] = Math.random();
  }
  dustGeo = track(new THREE.BufferGeometry());
  dustGeo.setAttribute("position", new THREE.BufferAttribute(dustPositions, 3));
  dustGeo.setAttribute("color", new THREE.BufferAttribute(dustColors, 3));
  dustGeo.setDrawRange(0, params.dust);
  dustPts = new THREE.Points(
    dustGeo,
    track(
      new THREE.PointsMaterial({
        size: 0.5,
        map: dot,
        transparent: true,
        opacity: 0.7,
        vertexColors: true,
        blending: THREE.AdditiveBlending,
        depthWrite: false,
        sizeAttenuation: true,
      }),
    ),
  );
  dustPts.frustumCulled = false;
  scene.add(dustPts);

  {
    const count = 1400;
    const positions = new Float32Array(count * 3);
    const colors = new Float32Array(count * 3);
    const white = new THREE.Color("#ffffff");
    const ice = new THREE.Color("#aec6ff");
    const color = new THREE.Color();
    for (let index = 0; index < count; index += 1) {
      const direction = new THREE.Vector3(rand(-1, 1), rand(-1, 1), rand(-1, 1))
        .normalize()
        .multiplyScalar(rand(170, 240));
      positions.set([direction.x, direction.y, direction.z], index * 3);
      color.copy(white).lerp(ice, Math.random());
      const brightness = rand(0.35, 1);
      colors.set([color.r * brightness, color.g * brightness, color.b * brightness], index * 3);
    }
    const geometry = track(new THREE.BufferGeometry());
    geometry.setAttribute("position", new THREE.BufferAttribute(positions, 3));
    geometry.setAttribute("color", new THREE.BufferAttribute(colors, 3));
    stars = new THREE.Points(
      geometry,
      track(
        new THREE.PointsMaterial({
          size: 1.5,
          map: dot,
          transparent: true,
          opacity: 0.8,
          vertexColors: true,
          blending: THREE.AdditiveBlending,
          depthWrite: false,
          fog: false,
        }),
      ),
    );
    stars.frustumCulled = false;
    scene.add(stars);
  }

  for (let index = 0; index < 5; index += 1) {
    const material = track(
      new THREE.SpriteMaterial({
        map: soft,
        transparent: true,
        opacity: rand(0.1, 0.16),
        blending: THREE.AdditiveBlending,
        depthWrite: false,
        fog: false,
        rotation: rand(TAU),
      }),
    );
    const sprite = new THREE.Sprite(material);
    sprite.position
      .copy(new THREE.Vector3(rand(-1, 1), rand(-0.7, 0.7), rand(-1, -0.2)).normalize())
      .multiplyScalar(rand(60, 95));
    sprite.scale.setScalar(rand(65, 125));
    scene.add(sprite);
    nebulas.push({ material, rot0: material.rotation, spin: rand(-0.015, 0.015) });
  }

  for (let index = 0; index < 2; index += 1) {
    const material = track(
      new THREE.SpriteMaterial({
        map: soft,
        transparent: true,
        opacity: 0.13,
        blending: THREE.AdditiveBlending,
        depthWrite: false,
        fog: false,
      }),
    );
    const sprite = new THREE.Sprite(material);
    sprite.position.set(index ? 11 : -11, 0, -34);
    sprite.scale.set(17, 78, 1);
    scene.add(sprite);
    glowCols.push({ sprite, material, x0: sprite.position.x, phase: index * Math.PI });
  }

  assignColors();
}

function assignColors() {
  if (!coreInst) return;
  const palette = NEON_PALETTES[params.palette] || NEON_PALETTES[0];
  const stops = palette.colors.map((color) => new THREE.Color(color));
  for (let index = 0; index < MAX; index += 1) {
    sampleStops(stops, cubes[index].colT, cubes[index].col);
    cubes[index].coreCol.copy(cubes[index].col).multiplyScalar(0.07);
    coreInst.setColorAt(index, cubes[index].coreCol);
  }
  if (coreInst.instanceColor) coreInst.instanceColor.needsUpdate = true;
  const attribute = dustGeo?.getAttribute("color");
  if (!attribute) return;
  const color = new THREE.Color();
  const dustColor = new THREE.Color(palette.dust);
  for (let index = 0; index < MAXP; index += 1) {
    sampleStops(stops, dustColT[index], color).lerp(dustColor, 0.35);
    attribute.setXYZ(index, color.r, color.g, color.b);
  }
  attribute.needsUpdate = true;
}

function applyPalette() {
  const palette = NEON_PALETTES[params.palette] || NEON_PALETTES[0];
  if (document.documentElement.dataset.theme === "neon") {
    const meta = document.querySelector('meta[name="theme-color"]');
    if (meta) meta.setAttribute("content", palette.bg);
  }
  if (!renderer) return;
  scene.background.set(palette.bg);
  scene.fog.color.set(palette.fog);
  ambLight.color.set(palette.fill);
  keyLight.color.set(palette.key);
  rimLight.color.set(palette.rim);
  orbA.color.set(palette.colors[0]);
  orbB.color.set(palette.colors[2]);
  coreMat.emissive.set(palette.fill);
  nebulas.forEach((nebula, index) => nebula.material.color.set(palette.nebula[index % 3]));
  glowCols.forEach((glow, index) => glow.material.color.set(palette.colors[index ? 2 : 0]));
  assignColors();
}

/* ---------- simulation ---------- */
function updateField(dt, camDist, tf) {
  const count = Math.min(params.count, MAX);
  const aspect = camera.aspect;
  const size = params.size;
  const speed = params.speed;
  const sway = params.sway;
  const spin = params.spin;
  const depth = params.depth;
  for (let index = 0; index < count; index += 1) {
    const cube = cubes[index];
    const z = Math.min(cube.nz * DZ * depth, camDist - 6);
    const distance = Math.max(camDist - z, 4);
    const halfHeight = tf * distance;
    const h = halfHeight * 1.35;
    const w = halfHeight * aspect * 1.12;

    let y = cube.y + dt * cube.v * speed;
    if (y > h || y < -h) y = (((y + h) % (2 * h)) + 2 * h) % (2 * h) - h;
    cube.y = y;

    const fade = 1 - smooth(0.72, 0.98, Math.abs(y) / h);
    const x = cube.nx * w + Math.sin(t * cube.sf + cube.sp) * sway * cube.sa * w;
    _p.set(x, y, z);
    _e.set(t * spin * cube.rx + cube.sp, t * spin * cube.ry, t * spin * cube.rz);
    _q.setFromEuler(_e);
    const scale = cube.s * size * fade;
    _s.set(scale, scale * (1 + Math.min((speed * cube.v * 0.012), 0.45)), scale);
    _m.compose(_p, _q, _s);
    coreInst.setMatrixAt(index, _m);
    frameInst.setMatrixAt(index, _m);
    _c.copy(cube.col).multiplyScalar((1.15 + 0.45 * (0.5 + 0.5 * Math.sin(t * 1.8 + cube.pp))) * fade);
    frameInst.setColorAt(index, _c);
  }
  coreInst.instanceMatrix.needsUpdate = true;
  frameInst.instanceMatrix.needsUpdate = true;
  if (frameInst.instanceColor) {
    frameInst.instanceColor.setUsage(THREE.DynamicDrawUsage);
    frameInst.instanceColor.needsUpdate = true;
  }
}

function updateDust(dt, camDist, tf) {
  const count = Math.min(params.dust, MAXP);
  if (!count) return;
  const aspect = camera.aspect;
  const speed = params.speed;
  const sway = params.sway;
  const depth = params.depth;
  const attribute = dustGeo.getAttribute("position");
  for (let index = 0; index < count; index += 1) {
    const z = Math.min(dustZ[index] * DZ * depth, camDist - 6);
    const distance = Math.max(camDist - z, 4);
    const halfHeight = tf * distance;
    const h = halfHeight * 1.35;
    const w = halfHeight * aspect * 1.12;
    let y = dustY[index] + dt * dustV[index] * speed;
    if (y > h || y < -h) y = (((y + h) % (2 * h)) + 2 * h) % (2 * h) - h;
    dustY[index] = y;
    attribute.setXYZ(
      index,
      dustX[index] * w + Math.sin(t * 0.35 + dustP[index]) * sway * w * 0.05,
      y,
      z,
    );
  }
  attribute.needsUpdate = true;
}

/* ---------- camera ---------- */
function updateCamera(dt) {
  camBase.set(
    Math.sin(orbit.azimuth) * Math.sin(orbit.polar) * orbit.distance,
    Math.cos(orbit.polar) * orbit.distance,
    Math.cos(orbit.azimuth) * Math.sin(orbit.polar) * orbit.distance,
  );
  if (introK < 1) {
    introK = Math.min(1, introK + dt / 2.2);
    camera.position.lerpVectors(camStart, camBase, 1 - Math.pow(1 - introK, 3));
  } else {
    camera.position.copy(camBase);
  }

  const smoothFactor = Math.min(1, dt * 3);
  pxs += (ptx - pxs) * smoothFactor;
  pys += (pty - pys) * smoothFactor;
  camOffset.set(
    pxs * params.parallax * 2.4 + Math.sin(t * 0.09) * params.drift * 1.8,
    -pys * params.parallax * 1.5 + Math.cos(t * 0.073) * params.drift * 1.2,
    Math.sin(t * 0.05) * params.drift * 0.8,
  );
  camera.position.add(camOffset);
  lookTarget.copy(center).add(camOffset);
  camera.lookAt(lookTarget);
}

/* ---------- quality ---------- */
function targetDpr() {
  const cap = Math.min(window.devicePixelRatio || 1, 2);
  if (params.quality === "eco") return 1;
  if (params.quality === "high") return cap;
  return autoDpr;
}

function applyDpr() {
  if (!renderer || !composer) return;
  const dpr = targetDpr();
  renderer.setPixelRatio(dpr);
  composer.setPixelRatio(dpr);
  composer.setSize(window.innerWidth, window.innerHeight);
}

function autoQuality(now) {
  if (params.quality !== "auto" || interacting || now - lastInteract < 2500 || now - lastAdapt < 2000) return;
  const cap = Math.min(window.devicePixelRatio || 1, 2);
  if (fps < 38 && autoDpr > 1) {
    autoDpr = Math.max(1, autoDpr - 0.25);
    applyDpr();
    lastAdapt = now;
  } else if (fps > 57 && autoDpr < cap) {
    autoDpr = Math.min(cap, autoDpr + 0.25);
    applyDpr();
    lastAdapt = now;
  }
}

/* ---------- parameters ---------- */
function applyParam(key) {
  if (key === "palette" || key === "uiPalette") {
    applyNeonUiColors(params.uiPalette, params.palette);
  }
  if (!renderer) return;
  switch (key) {
    case "count":
      coreInst.count = Math.min(params.count, MAX);
      frameInst.count = Math.min(params.count, MAX);
      break;
    case "palette":
      applyPalette();
      break;
    case "bloom":
      bloomPass.strength = params.bloom;
      break;
    case "fog":
      scene.fog.density = params.fog * 0.028;
      break;
    case "dust":
      dustGeo.setDrawRange(0, params.dust);
      break;
    case "dim":
      filmPass.uniforms.uDim.value = params.dim;
      break;
    case "fov":
      camera.fov = params.fov;
      camera.updateProjectionMatrix();
      break;
    case "vignette":
      filmPass.uniforms.uVig.value = params.vignette;
      break;
    case "grain":
      filmPass.uniforms.uGrain.value = params.grain;
      break;
    case "aberration":
      filmPass.uniforms.uAber.value = params.aberration;
      break;
    case "wireframe":
      coreInst.visible = !params.wireframe;
      break;
    case "orbit":
      document.body.classList.toggle("no-orbit", !params.orbit);
      if (!params.orbit) endDrag();
      break;
    case "quality":
      applyDpr();
      break;
    default:
      break;
  }
}

function applyAll() {
  for (const key of Object.keys(params)) applyParam(key);
  applyNeonGlass(params.glass);
}

function onParamsChanged(next) {
  const previous = params;
  params = next;
  for (const key of Object.keys(next)) {
    if (previous[key] !== next[key]) applyParam(key);
  }
  applyNeonGlass(params.glass);
  if (!raf && running) renderStatic();
}

/* ---------- frame loop ---------- */
function renderStatic() {
  if (!composer || !camera) return;
  if (reduced) introK = 1;
  updateCamera(0);
  const camDist = camera.position.distanceTo(center);
  const tf = Math.tan((camera.fov * Math.PI) / 360);
  updateField(0, camDist, tf);
  updateDust(0, camDist, tf);
  orbA.position.set(16, 0, 10);
  orbB.position.set(-16, 0, 6);
  stars.rotation.y = 0;
  nebulas.forEach((nebula) => {
    nebula.material.rotation = nebula.rot0;
  });
  glowCols.forEach((glow) => {
    glow.sprite.position.x = glow.x0;
    glow.material.opacity = 0.125;
  });
  if (filmPass) filmPass.uniforms.uTime.value = 0;
  composer.render();
}

function tick(now) {
  if (!running || userPaused || hidden) {
    raf = 0;
    return;
  }
  raf = requestAnimationFrame(tick);

  const delta = Math.min((now - lastT) / 1000, 0.05) || 0.016;
  lastT = now;
  t += delta;

  updateCamera(delta);
  const camDist = camera.position.distanceTo(center);
  const tf = Math.tan((camera.fov * Math.PI) / 360);

  updateField(delta, camDist, tf);
  updateDust(delta, camDist, tf);

  orbA.position.set(
    Math.cos(t * 0.22) * 16,
    Math.sin(t * 0.17) * 12,
    10 + Math.sin(t * 0.2) * 6,
  );
  orbB.position.set(
    Math.cos(t * 0.22 + Math.PI) * 16,
    Math.sin(t * 0.19 + 1) * 12,
    6 + Math.cos(t * 0.23) * 6,
  );
  stars.rotation.y = -t * 0.004;
  nebulas.forEach((nebula) => {
    nebula.material.rotation = nebula.rot0 + t * nebula.spin;
  });
  glowCols.forEach((glow) => {
    glow.sprite.position.x = glow.x0 + Math.sin(t * 0.12 + glow.phase) * 3;
    glow.material.opacity = 0.1 + 0.05 * (0.5 + 0.5 * Math.sin(t * 0.5 + glow.phase));
  });

  filmPass.uniforms.uTime.value = now * 0.001;
  composer.render();

  if (delta > 0) {
    fpsFrames += 1;
    fpsAcc += delta;
    if (fpsAcc >= 0.5) {
      fps = Math.round(fpsFrames / fpsAcc);
      fpsFrames = 0;
      fpsAcc = 0;
      autoQuality(now);
    }
  }
}

function startLoop() {
  if (!running || userPaused || hidden || raf) return;
  if (reduced) {
    renderStatic();
    return;
  }
  lastT = performance.now();
  raf = requestAnimationFrame(tick);
}

function stopLoop() {
  if (raf) cancelAnimationFrame(raf);
  raf = 0;
}

/* ---------- events ---------- */
function onResize() {
  if (!renderer || !camera) return;
  const width = Math.max(1, window.innerWidth);
  const height = Math.max(1, window.innerHeight);
  camera.aspect = width / height;
  camera.updateProjectionMatrix();
  renderer.setSize(width, height, false);
  composer.setSize(width, height);
  if (!raf) renderStatic();
}

function onPointerMove(event) {
  ptx = (event.clientX / Math.max(1, window.innerWidth)) * 2 - 1;
  pty = (event.clientY / Math.max(1, window.innerHeight)) * 2 - 1;
}

function onPointerLeave() {
  ptx = 0;
  pty = 0;
}

function onDragMove(event) {
  if (!drag.active) return;
  const dx = event.clientX - drag.x;
  const dy = event.clientY - drag.y;
  if (!drag.moved && dx * dx + dy * dy > 16) {
    drag.moved = true;
    if (canvas) canvas.classList.add("grabbing");
  }
  drag.x = event.clientX;
  drag.y = event.clientY;
  if (!drag.moved) return;
  event.preventDefault();
  orbit.azimuth = clamp(orbit.azimuth + dx * 0.0025, -ORBIT_AZIMUTH, ORBIT_AZIMUTH);
  orbit.polar = clamp(orbit.polar - dy * 0.0025, POLAR_MIN, POLAR_MAX);
  introK = 1;
  interacting = true;
  lastInteract = performance.now();
}

function endDrag() {
  if (!drag.active) return;
  drag.active = false;
  drag.moved = false;
  interacting = false;
  lastInteract = performance.now();
  if (canvas) canvas.classList.remove("grabbing");
  window.removeEventListener("pointermove", onDragMove);
  window.removeEventListener("pointerup", endDrag);
  window.removeEventListener("pointercancel", endDrag);
}

function onPointerDown(event) {
  if (!running || !params.orbit || reduced || userPaused || hidden) return;
  if (event.button !== 0 || event.pointerType === "touch") return;
  const target = event.target;
  if (
    target &&
    target.closest &&
    target.closest(
      'button,a,input,select,textarea,label,summary,option,[contenteditable="true"],[role="button"],[data-action],dialog,.panel,.sidebar,.topbar,.settings-nav,.neon-ui',
    )
  ) {
    return;
  }
  const selection = window.getSelection?.();
  if (selection && selection.toString()) return;
  drag.active = true;
  drag.moved = false;
  drag.x = event.clientX;
  drag.y = event.clientY;
  window.addEventListener("pointermove", onDragMove, { passive: false });
  window.addEventListener("pointerup", endDrag);
  window.addEventListener("pointercancel", endDrag);
}

function onVisibilityChange() {
  hidden = document.hidden;
  if (hidden) stopLoop();
  else if (running && !userPaused) startLoop();
}

function onWindowBlur() {
  stopLoop();
}

function onWindowFocus() {
  if (running && !userPaused && !hidden) startLoop();
}

function onReducedMotionChange(event) {
  reduced = Boolean(event.matches);
  if (!running) return;
  if (reduced) {
    stopLoop();
    renderStatic();
  } else if (!userPaused && !hidden) {
    startLoop();
  }
}

function onContextLost(event) {
  event.preventDefault();
  stopLoop();
  showFallback();
}

function onContextRestored() {
  hideFallback();
  if (!running) return;
  onResize();
  startLoop();
}

function bind() {
  window.addEventListener("resize", onResize);
  window.addEventListener("pointermove", onPointerMove, { passive: true });
  window.addEventListener("pointerleave", onPointerLeave);
  window.addEventListener("pointerdown", onPointerDown);
  window.addEventListener("blur", onWindowBlur);
  window.addEventListener("focus", onWindowFocus);
  document.addEventListener("visibilitychange", onVisibilityChange);

  if (canvas) {
    canvas.addEventListener("webglcontextlost", onContextLost);
    canvas.addEventListener("webglcontextrestored", onContextRestored);
  }

  if (typeof window.matchMedia === "function") {
    motionQuery = window.matchMedia("(prefers-reduced-motion: reduce)");
    reduced = motionQuery.matches;
    if (typeof motionQuery.addEventListener === "function") {
      motionQuery.addEventListener("change", onReducedMotionChange);
    } else if (typeof motionQuery.addListener === "function") {
      motionQuery.addListener(onReducedMotionChange);
    }
  }
}

function unbind() {
  endDrag();
  window.removeEventListener("resize", onResize);
  window.removeEventListener("pointermove", onPointerMove);
  window.removeEventListener("pointerleave", onPointerLeave);
  window.removeEventListener("pointerdown", onPointerDown);
  window.removeEventListener("blur", onWindowBlur);
  window.removeEventListener("focus", onWindowFocus);
  document.removeEventListener("visibilitychange", onVisibilityChange);

  if (canvas) {
    canvas.removeEventListener("webglcontextlost", onContextLost);
    canvas.removeEventListener("webglcontextrestored", onContextRestored);
  }
  if (motionQuery) {
    if (typeof motionQuery.removeEventListener === "function") {
      motionQuery.removeEventListener("change", onReducedMotionChange);
    } else if (typeof motionQuery.removeListener === "function") {
      motionQuery.removeListener(onReducedMotionChange);
    }
    motionQuery = null;
  }
}

/* ---------- fallback / teardown ---------- */
function showFallback() {
  if (fallback) fallback.classList.add("show");
}

function hideFallback() {
  if (fallback) fallback.classList.remove("show");
}

function freshCanvas() {
  const existing = document.getElementById("neonBackdrop");
  if (!existing || !existing.parentNode) return existing;
  const replacement = existing.cloneNode(false);
  existing.parentNode.replaceChild(replacement, existing);
  return replacement;
}

function webglSupported() {
  try {
    const probe = document.createElement("canvas");
    const context = probe.getContext("webgl2") || probe.getContext("webgl");
    if (!context) return false;
    const lose = context.getExtension("WEBGL_lose_context");
    if (lose) lose.loseContext();
    return true;
  } catch (_) {
    return false;
  }
}

function teardown() {
  stopLoop();
  if (unsubscribe) {
    unsubscribe();
    unsubscribe = null;
  }
  cubes.length = 0;
  nebulas.length = 0;
  glowCols.length = 0;
  dustPts = null;
  dustGeo = null;
  stars = null;
  coreInst = null;
  frameInst = null;
  coreGeo = null;
  frameGeo = null;
  coreMat = null;

  if (scene) {
    while (scene.children.length) scene.remove(scene.children[0]);
  }
  if (composer) {
    try {
      composer.dispose();
    } catch (_) {
      /* ignore */
    }
  }
  if (renderer) {
    renderer.dispose();
    if (typeof renderer.forceContextLoss === "function") renderer.forceContextLoss();
  }
  renderer = null;
  scene = null;
  camera = null;
  composer = null;
  bloomPass = null;
  filmPass = null;
  ambLight = null;
  keyLight = null;
  rimLight = null;
  orbA = null;
  orbB = null;
  disposeResources();
}

/* ---------- public API ---------- */
export function startNeon() {
  if (running) {
    setNeonPaused(false);
    return;
  }
  params = getNeonParams();
  applyNeonUiColors(params.uiPalette, params.palette);
  if (!unsubscribe) unsubscribe = subscribeNeonParams(onParamsChanged);
  canvas = freshCanvas() || canvas;
  if (!canvas) return;
  if (!webglSupported()) {
    showFallback();
    return;
  }

  try {
    initThree();
    buildScene();
    bind();
    running = true;
    userPaused = false;
    hidden = document.hidden;
    introK = 0;
    t = 0;
    ptx = 0;
    pty = 0;
    pxs = 0;
    pys = 0;
    orbit.azimuth = 0;
    orbit.polar = Math.PI * 0.5;
    orbit.distance = 32;
    applyAll();
    onResize();
    hideFallback();
    startLoop();
  } catch (error) {
    console.warn("Neon backdrop WebGL unavailable, using CSS fallback.", error);
    unbind();
    teardown();
    running = false;
    showFallback();
  }
}

export function stopNeon() {
  running = false;
  userPaused = false;
  unbind();
  teardown();
  hideFallback();
  document.body.classList.remove("no-orbit");
}

export function setNeonPaused(value) {
  userPaused = Boolean(value);
  if (!running) return;
  if (userPaused) {
    stopLoop();
    renderStatic();
  } else if (!hidden) {
    startLoop();
  }
}

export function isNeonRunning() {
  return running;
}

export function isNeonPaused() {
  return userPaused;
}
