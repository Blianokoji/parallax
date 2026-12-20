// OWNER: Neon. Contract (see vault/Spec.md#Seams).
export interface SceneMeta {
  id: string;
  name: string;
  description: string;
}

export interface SceneHandle {
  /** Host pause/resume (covered or locked display). Combined with page visibility and
   * reduced motion: paused cancels the frame loop, resuming redraws at once. */
  setActive(active: boolean): void;
  dispose(): void;
}

/** One member window of a spanned scene, in physical pixels (OS coordinates, y down). */
export interface SpanView {
  /** Member origin inside the union. */
  x: number;
  y: number;
  /** Union size. */
  width: number;
  height: number;
  /** Member size. */
  monW: number;
  monH: number;
  /** Shared wall-clock start: every member computes the same scene time. */
  epochMs: number;
}

interface SceneDefinition extends SceneMeta {
  fragmentBody: string;
  fallbackGradient: string;
}

const VERTEX_SHADER = `#version 300 es
void main() {
  vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
  gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
`;

const COMMON_GLSL = `#version 300 es
precision highp float;

uniform float u_time;
// Spans: this window's offset inside the union (bottom-up, drawing-buffer pixels) and the
// union's size. A single display has offset 0 and its own size.
uniform vec2 u_span_offset;
uniform vec2 u_span_res;
out vec4 fragColor;

vec4 spanFragCoord() {
  return vec4(gl_FragCoord.xy + u_span_offset, gl_FragCoord.zw);
}

mat2 rot(float a) {
  float c = cos(a), s = sin(a);
  return mat2(c, -s, s, c);
}

float hash21(vec2 p) {
  p = fract(p * vec2(123.34, 456.21));
  p += dot(p, p + 45.32);
  return fract(p.x * p.y);
}

float noise(vec2 p) {
  vec2 i = floor(p);
  vec2 f = fract(p);
  vec2 u = f * f * (3.0 - 2.0 * f);
  return mix(
    mix(hash21(i), hash21(i + vec2(1.0, 0.0)), u.x),
    mix(hash21(i + vec2(0.0, 1.0)), hash21(i + vec2(1.0, 1.0)), u.x),
    u.y
  );
}

float fbm(vec2 p) {
  float v = 0.0;
  float a = 0.5;
  mat2 m = mat2(0.80, -0.60, 0.60, 0.80);
  for (int i = 0; i < 4; i++) {
    v += a * noise(p);
    p = m * p * 2.02 + vec2(17.1, 31.7);
    a *= 0.5;
  }
  return v;
}

float starLayer(vec2 p, float scale, float density, float minRes, float t) {
  vec2 gv = p * scale;
  vec2 id = floor(gv);
  vec2 f = fract(gv) - 0.5;
  float rnd = hash21(id);
  if (rnd < density) return 0.0;
  vec2 offset = vec2(hash21(id + 13.7), hash21(id + 29.3)) - 0.5;
  float d = length(f - offset * 0.72);
  float px = scale / max(minRes, 1.0);
  float radius = max(0.025, px * 1.15);
  float core = smoothstep(radius * 1.8, radius * 0.25, d);
  float twinkle = 0.72 + 0.28 * sin(t * (0.7 + fract(rnd * 19.3) * 1.1) + rnd * 62.83);
  float brightness = smoothstep(density, 1.0, rnd);
  return core * twinkle * (0.35 + 0.65 * brightness);
}

vec3 finish(vec3 col) {
  col = max(col, 0.0);
  col = col / (1.0 + col * 0.22);
  col = pow(col, vec3(1.0 / 2.2));
  float d = (hash21(gl_FragCoord.xy) - 0.5) / 255.0;
  return clamp(col + d, 0.0, 1.0);
}
`;

const SCENE_DEFS: readonly SceneDefinition[] = [
  {
    id: "aurora",
    name: "Aurora",
    description: "Slow northern light ribbons drifting over a dark polar sky.",
    fallbackGradient:
      "radial-gradient(ellipse 85% 55% at 50% 42%, #0e4f4c 0%, #0a1f36 45%, #030712 100%)",
    fragmentBody: `
void main() {
  vec2 res = max(u_span_res, vec2(1.0));
  vec2 uv = spanFragCoord().xy / res;
  float minRes = min(res.x, res.y);
  vec2 p = (spanFragCoord().xy - 0.5 * res) / minRes;
  float portrait = smoothstep(1.05, 0.75, res.x / res.y);
  float t = u_time;

  // Deep polar night sky
  vec3 zenith = vec3(0.004, 0.008, 0.022);
  vec3 midSky = vec3(0.008, 0.020, 0.044);
  vec3 horizon = vec3(0.016, 0.048, 0.072);
  vec3 col = mix(horizon, midSky, smoothstep(0.05, 0.48, uv.y));
  col = mix(col, zenith, smoothstep(0.42, 0.96, uv.y));

  // Aspect-adapted aurora coordinates (vertical stretch slightly taller in portrait)
  vec2 q = p;
  q.y = (q.y - mix(-0.04, 0.04, portrait)) * mix(1.0, 0.72, portrait);

  vec3 aurora = vec3(0.0);
  for (int i = 0; i < 3; i++) {
    float fi = float(i);
    float speed = 0.055 + fi * 0.018;
    float freq = 1.45 + fi * 0.55;
    float wave =
      0.11 * sin(q.x * freq + t * speed + fi * 2.1) +
      0.06 * sin(q.x * (freq * 1.9) - t * (speed * 0.8) + fi * 4.3);
    float drift = fbm(vec2(q.x * 1.15 + t * (0.028 + fi * 0.01), fi * 3.7 + t * 0.012));
    float baseY = -0.14 + fi * 0.085 + wave + (drift - 0.5) * 0.22;

    float dy = q.y - baseY;
    float bottomEdge = smoothstep(-0.045, 0.022, dy);
    float topFade = exp(-max(dy, 0.0) * (4.0 - fi * 0.45));
    float ribbon = bottomEdge * topFade;

    // Vertical luminous curtain folds
    float rays = fbm(vec2(q.x * (4.2 + fi * 1.4) + sin(t * 0.07 + fi) * 0.45, dy * 1.15 - t * 0.04));
    float shimmer = 0.42 + 0.58 * smoothstep(0.24, 0.78, rays);

    vec3 lowCol = mix(vec3(0.04, 0.78, 0.52), vec3(0.06, 0.62, 0.74), fi * 0.35);
    vec3 highCol = mix(vec3(0.06, 0.34, 0.68), vec3(0.36, 0.12, 0.58), clamp(dy * 2.6 + fi * 0.25, 0.0, 1.0));
    vec3 tint = mix(lowCol, highCol, smoothstep(0.02, 0.32, dy));

    aurora += tint * ribbon * shimmer * (0.58 - fi * 0.12);
  }

  // Gentle vertical framing mask so zenith and bottom remain calm
  float auroraMask = smoothstep(0.08, 0.26, uv.y) * smoothstep(0.98, 0.62, uv.y);
  col += aurora * auroraMask;

  // Sparse crisp stars in upper sky
  float starMask = smoothstep(0.18, 0.55, uv.y) * clamp(1.0 - length(aurora) * 1.1, 0.15, 1.0);
  float s1 = starLayer(p + vec2(0.0, 0.1), 16.0, 0.945, minRes, t);
  float s2 = starLayer(p * 1.15 + vec2(3.4, 1.2), 28.0, 0.968, minRes, t * 1.1);
  col += (vec3(0.76, 0.86, 1.0) * s1 * 0.65 + vec3(0.95, 0.92, 0.85) * s2 * 0.42) * starMask;

  // Soft dark water/mist sheen at the very bottom
  float mistBand = smoothstep(0.20, 0.0, uv.y);
  float ripple = 0.85 + 0.15 * noise(vec2(p.x * 7.0, uv.y * 42.0 + t * 0.2));
  vec3 reflectTint = vec3(0.02, 0.11, 0.12) * (0.6 + 0.4 * sin(p.x * 1.4 + t * 0.06));
  col = mix(col, reflectTint * ripple, mistBand * 0.55);

  // Subtle edge vignette
  float vig = 1.0 - 0.28 * dot(uv - 0.5, uv - 0.5);
  fragColor = vec4(finish(col * vig), 1.0);
}
`,
  },
  {
    id: "tides",
    name: "Tides",
    description: "Layered translucent ink waves moving in slow parallax.",
    fallbackGradient:
      "linear-gradient(180deg, #0b1626 0%, #152b44 38%, #0d1d31 68%, #050a14 100%)",
    fragmentBody: `
void main() {
  vec2 res = max(u_span_res, vec2(1.0));
  vec2 uv = spanFragCoord().xy / res;
  float minRes = min(res.x, res.y);
  vec2 p = (spanFragCoord().xy - 0.5 * res) / minRes;
  float portrait = smoothstep(1.05, 0.75, res.x / res.y);
  float t = u_time;

  // Calm twilight mist backdrop
  vec3 skyTop = vec3(0.014, 0.028, 0.056);
  vec3 skyMid = vec3(0.042, 0.078, 0.126);
  vec3 skyLow = vec3(0.078, 0.128, 0.185);
  vec3 col = mix(skyLow, skyMid, smoothstep(0.25, 0.66, uv.y));
  col = mix(col, skyTop, smoothstep(0.60, 1.0, uv.y));

  // Soft moonlit atmospheric glow (re-centered in portrait)
  vec2 glowCenter = vec2(mix(-0.22, 0.0, portrait), mix(0.24, 0.34, portrait));
  float glowDist = length(p - glowCenter);
  col += vec3(0.11, 0.16, 0.22) * exp(-glowDist * glowDist * 4.2);

  // Subtle sky grain / mist veil
  float mist = fbm(vec2(p.x * 1.6 + t * 0.015, p.y * 2.2 - t * 0.008));
  col += vec3(0.018, 0.032, 0.048) * smoothstep(0.35, 0.85, mist) * smoothstep(0.30, 0.85, uv.y);

  // 6 layered sumi-ink wave silhouettes (y anchored in uv.y, curves in isotropic p.x)
  float px = 1.6 / res.y;
  for (int i = 0; i < 6; i++) {
    float fi = float(i);
    float k = fi / 5.0; // 0 = farthest, 1 = nearest
    float baseY = mix(mix(0.60, 0.66, portrait), mix(0.12, 0.14, portrait), k);
    float dir = mod(fi, 2.0) < 0.5 ? 1.0 : -1.0;
    float speed = (0.09 + k * 0.07) * dir;
    float freq = 1.9 + fi * 0.38;

    float swell =
      sin(p.x * freq + t * speed + fi * 1.7) * 0.024 +
      sin(p.x * (freq * 1.85) - t * (speed * 0.65) + fi * 3.1) * 0.012 +
      (fbm(vec2(p.x * 1.3 + t * speed * 0.25, fi * 2.3)) - 0.5) * 0.036;

    // Gentle amplitude scale so waves stay balanced in tall portrait frames
    float h = baseY + swell * mix(1.0, 0.82, portrait);
    float d = uv.y - h; // negative inside the wave body

    float mask = smoothstep(px, -px, d);
    float depth = clamp(-d / max(baseY, 0.1), 0.0, 1.0);

    // Ink body transitions from misty slate-teal in back to deep obsidian-indigo in front
    vec3 bodyTop = mix(vec3(0.055, 0.115, 0.175), vec3(0.008, 0.022, 0.046), k);
    vec3 bodyDeep = mix(vec3(0.024, 0.056, 0.098), vec3(0.003, 0.007, 0.018), k);
    vec3 layerCol = mix(bodyTop, bodyDeep, smoothstep(0.0, 0.42, depth));

    // Delicate luminous rim along each wave crest
    float crest = exp(-max(-d, 0.0) * mix(55.0, 75.0, portrait));
    float sheen = 0.55 + 0.45 * exp(-pow(p.x - glowCenter.x, 2.0) * 1.8);
    vec3 rimCol = mix(vec3(0.20, 0.34, 0.46), vec3(0.10, 0.20, 0.30), k);
    layerCol += rimCol * crest * sheen * (0.48 - k * 0.14);

    // Subtle silk striations inside the ink body
    float silk = noise(vec2(p.x * (3.0 + fi), depth * 12.0 + t * 0.05 * dir));
    layerCol += vec3(0.010, 0.022, 0.034) * (silk - 0.5) * (1.0 - k * 0.5);

    col = mix(col, layerCol, mask * (0.86 + 0.14 * k));
  }

  float vig = 1.0 - 0.24 * dot(uv - 0.5, uv - 0.5);
  fragColor = vec4(finish(col * vig), 1.0);
}
`,
  },
  {
    id: "nebula",
    name: "Nebula",
    description: "Soft deep-space dust clouds with sparse twinkling stars.",
    fallbackGradient:
      "radial-gradient(ellipse 75% 75% at 52% 48%, #2a1838 0%, #101930 48%, #04050c 100%)",
    fragmentBody: `
void main() {
  vec2 res = max(u_span_res, vec2(1.0));
  vec2 uv = spanFragCoord().xy / res;
  float minRes = min(res.x, res.y);
  vec2 p = (spanFragCoord().xy - 0.5 * res) / minRes;
  float portrait = smoothstep(1.05, 0.75, res.x / res.y);
  float t = u_time;

  // Align the cosmic dust river along the longer screen axis
  vec2 q = rot(mix(0.32, 1.05, portrait)) * p;

  // Deep space base gradient
  vec3 col = mix(vec3(0.004, 0.005, 0.014), vec3(0.012, 0.010, 0.028), uv.y);

  // Two-stage domain-warped fbm dust clouds
  vec2 drift = vec2(t * 0.012, -t * 0.008);
  vec2 w = vec2(
    fbm(q * 1.45 + drift),
    fbm(q * 1.45 + vec2(5.2, 1.3) - drift * 0.85)
  );
  float cloudA = fbm(q * 1.75 + 1.15 * w + vec2(0.0, t * 0.007));
  float cloudB = fbm(q * 2.85 - 0.85 * w + vec2(3.7, -t * 0.009));

  // Soft axial + radial envelope keeps quiet dark space around the edges
  float band = exp(-q.y * q.y * 4.2);
  float core = exp(-dot(q * vec2(0.75, 1.35), q * vec2(0.75, 1.35)) * 2.4);
  float env = 0.25 + 0.75 * max(band * 0.82, core);

  float dust1 = smoothstep(0.28, 0.84, cloudA) * env;
  float dust2 = smoothstep(0.34, 0.86, cloudB) * env;
  float filament = smoothstep(0.46, 0.82, cloudA * 0.6 + cloudB * 0.55) * core;

  vec3 plum = vec3(0.14, 0.04, 0.22);
  vec3 teal = vec3(0.04, 0.22, 0.36);
  vec3 rose = vec3(0.38, 0.13, 0.20);
  vec3 warmCore = vec3(0.56, 0.34, 0.24);

  col += plum * dust1 * 0.85;
  col += teal * dust2 * smoothstep(-0.6, 0.6, q.x + (w.x - 0.5)) * 0.75;
  col += rose * dust1 * dust2 * smoothstep(0.6, -0.5, q.x - (w.y - 0.5)) * 0.95;
  col += warmCore * filament * 0.58;

  // Dark absorbing dust lanes for depth
  float lane = smoothstep(0.56, 0.78, fbm(q * 3.1 + w * 0.9 + vec2(8.3, 2.1)));
  col *= 1.0 - lane * 0.38 * env;

  // Sparse multi-depth stars in isotropic space
  float s1 = starLayer(p, 14.0, 0.945, minRes, t);
  float s2 = starLayer(p * 1.1 + vec2(4.2, 2.7), 24.0, 0.962, minRes, t * 1.15);
  float s3 = starLayer(p * 0.9 + vec2(9.1, 6.4), 38.0, 0.976, minRes, t * 0.85);

  col += vec3(0.84, 0.90, 1.00) * s1 * 0.78;
  col += vec3(1.00, 0.93, 0.82) * s2 * 0.52;
  col += vec3(0.72, 0.84, 1.00) * s3 * 0.30;

  float vig = 1.0 - 0.30 * dot(uv - 0.5, uv - 0.5);
  fragColor = vec4(finish(col * vig), 1.0);
}
`,
  },
  {
    id: "dunes",
    name: "Dunes",
    description: "Twilight desert ridges under a slow drifting light sweep.",
    fallbackGradient:
      "linear-gradient(180deg, #13162b 0%, #3d243b 34%, #8d4939 54%, #351d2a 74%, #110b16 100%)",
    fragmentBody: `
float duneHeight(float x, float fi, float baseY, float portrait) {
  float f1 = 1.35 + fi * 0.42;
  float f2 = f1 * 2.15;
  float ridge =
    sin(x * f1 + fi * 2.35) * 0.042 +
    sin(x * f2 - fi * 1.7 + 0.8) * 0.018 +
    (noise(vec2(x * (1.2 + fi * 0.35) + fi * 7.1, fi * 3.3)) - 0.5) * 0.035;
  return baseY + ridge * mix(1.0, 0.78, portrait);
}

void main() {
  vec2 res = max(u_span_res, vec2(1.0));
  vec2 uv = spanFragCoord().xy / res;
  float minRes = min(res.x, res.y);
  vec2 p = (spanFragCoord().xy - 0.5 * res) / minRes;
  float portrait = smoothstep(1.05, 0.75, res.x / res.y);
  float t = u_time;

  float horizonY = mix(0.45, 0.49, portrait);

  // Dusk twilight sky gradient
  vec3 skyZenith = vec3(0.018, 0.022, 0.068);
  vec3 skyMid = vec3(0.145, 0.062, 0.118);
  vec3 skyHorizon = vec3(0.64, 0.25, 0.13);

  float skyT = clamp((uv.y - horizonY) / (1.0 - horizonY), 0.0, 1.0);
  vec3 col = mix(skyHorizon, skyMid, smoothstep(0.0, 0.42, skyT));
  col = mix(col, skyZenith, smoothstep(0.32, 0.98, skyT));

  // Slow drifting solar/horizon glow (re-centered in portrait, rule-of-thirds in landscape)
  float sweepX = mix(0.16, 0.0, portrait) + sin(t * 0.065) * mix(0.24, 0.12, portrait);
  vec2 sunPos = vec2(sweepX, (horizonY - 0.5) * (res.y / minRes) + 0.065);
  float sunDist = length(p - sunPos);
  col += vec3(0.85, 0.42, 0.18) * exp(-sunDist * sunDist * 6.5) * 0.55;
  col += vec3(0.95, 0.62, 0.34) * smoothstep(0.095, 0.032, sunDist) * 0.35;

  // Faint evening stars high in the zenith
  float highStars = starLayer(p, 18.0, 0.962, minRes, t * 0.7) * smoothstep(0.68, 0.95, uv.y);
  col += vec3(0.92, 0.88, 0.86) * highStars * 0.28;

  // 5 layered desert dune silhouettes with drifting rim light
  float px = 1.6 / res.y;
  float eps = 0.015;
  for (int i = 0; i < 5; i++) {
    float fi = float(i);
    float k = fi / 4.0;
    float baseY = mix(horizonY - 0.01, mix(0.11, 0.13, portrait), k);
    float xOff = fi * 0.35 + t * (0.004 + k * 0.003);

    float h = duneHeight(p.x + xOff, fi, baseY, portrait);
    float hR = duneHeight(p.x + xOff + eps, fi, baseY, portrait);
    float slope = clamp((hR - h) / eps, -1.0, 1.0);

    float d = uv.y - h;
    float mask = smoothstep(px, -px, d);
    float depth = clamp(-d / max(baseY, 0.1), 0.0, 1.0);

    // Light direction responds smoothly to slow light sweep
    float dxLight = sweepX - p.x;
    float lightDir = dxLight / sqrt(dxLight * dxLight + 0.09);
    float lightAlign = smoothstep(-0.35, 0.45, slope * lightDir);
    float sweepPool = exp(-pow((p.x - sweepX) * mix(1.35, 1.9, portrait), 2.0));

    // Atmospheric perspective: warm rose-terracotta far, deep plum-umber near
    vec3 litCol = mix(vec3(0.42, 0.17, 0.15), vec3(0.11, 0.045, 0.065), k);
    vec3 shadowCol = mix(vec3(0.16, 0.075, 0.115), vec3(0.016, 0.011, 0.028), k);
    vec3 duneCol = mix(shadowCol, litCol, (0.28 + 0.72 * lightAlign) * (0.45 + 0.55 * sweepPool));

    // Darken softly into the valley floor
    duneCol *= mix(1.0, 0.62, smoothstep(0.0, 0.48, depth));

    // Warm golden rim along the ridge crest where the light sweep kisses it
    float crest = exp(-max(-d, 0.0) * mix(65.0, 85.0, portrait));
    vec3 rimTint = mix(vec3(0.95, 0.48, 0.22), vec3(0.55, 0.24, 0.16), k);
    duneCol += rimTint * crest * (0.22 + 0.78 * sweepPool) * (0.48 - k * 0.14);

    col = mix(col, duneCol, mask);
  }

  float vig = 1.0 - 0.24 * dot(uv - 0.5, uv - 0.5);
  fragColor = vec4(finish(col * vig), 1.0);
}
`,
  },
  {
    id: "grid",
    name: "Horizon Grid",
    description: "Minimal perspective horizon glow fading into calm twilight.",
    fallbackGradient:
      "linear-gradient(180deg, #050814 0%, #101933 44%, #1d4a66 52%, #070c18 66%, #03050c 100%)",
    fragmentBody: `
void main() {
  vec2 res = max(u_span_res, vec2(1.0));
  vec2 uv = spanFragCoord().xy / res;
  float minRes = min(res.x, res.y);
  float portrait = smoothstep(1.05, 0.75, res.x / res.y);
  float t = u_time;

  float horizonY = mix(0.47, 0.48, portrait);
  vec2 p = vec2(
    (spanFragCoord().x - 0.5 * res.x) / minRes,
    (spanFragCoord().y - horizonY * res.y) / minRes
  );

  // Deep obsidian-slate sky & dark ground base
  vec3 skyTop = vec3(0.005, 0.008, 0.022);
  vec3 skyMid = vec3(0.018, 0.028, 0.068);
  vec3 groundBase = vec3(0.006, 0.010, 0.024);

  float above = smoothstep(-0.004, 0.004, p.y);
  float skyT = clamp((uv.y - horizonY) / max(1.0 - horizonY, 0.001), 0.0, 1.0);
  vec3 skyCol = mix(skyMid, skyTop, smoothstep(0.0, 0.82, skyT));

  // Subtle high stars above horizon
  float stars = starLayer(p, 16.0, 0.96, minRes, t * 0.8) * smoothstep(0.18, 0.75, skyT);
  skyCol += vec3(0.78, 0.88, 1.0) * stars * 0.32;

  // Soft breathing horizon bloom (calm ice-cyan core + muted violet shoulders)
  float pulse = 0.88 + 0.12 * sin(t * 0.35);
  float xSpread = mix(1.05, 1.75, portrait);
  float hBand = exp(-abs(p.y) * mix(11.0, 9.5, portrait));
  float centerPool = exp(-p.x * p.x * xSpread);
  vec3 horizonGlow =
    vec3(0.12, 0.52, 0.72) * hBand * centerPool * 0.75 * pulse +
    vec3(0.24, 0.11, 0.44) * exp(-abs(p.y) * 5.2) * (0.45 + 0.55 * centerPool) * 0.32;

  // Perspective ground plane with analytical anti-aliased grid (zero moire)
  vec3 groundCol = groundBase;
  if (p.y < 0.0) {
    float camH = mix(1.05, 1.25, portrait);
    float z = camH / max(-p.y, 0.002);
    vec2 g = vec2(p.x * z * 0.75, z * 0.55 + t * 0.32);

    vec2 fw = max(fwidth(g), vec2(0.0004));
    vec2 dist = abs(fract(g - 0.5) - 0.5) / fw;
    float majorLine = 1.0 - min(min(dist.x, dist.y), 1.0);
    // Smooth Nyquist fade near horizon so distant cells dissolve cleanly
    vec2 nyquist = smoothstep(0.48, 0.08, fw);
    float lineMask = majorLine * min(nyquist.x, nyquist.y);

    float fog = exp(-z * 0.13);
    float glowReach = exp(-p.x * p.x * (xSpread * 0.65));

    // Gentle travelling wave pulse receding along Z
    float zPulse = 0.78 + 0.22 * sin(z * 0.45 - t * 0.55);
    vec3 lineTint = mix(vec3(0.22, 0.16, 0.48), vec3(0.16, 0.68, 0.86), glowReach);
    groundCol += lineTint * lineMask * fog * zPulse * 0.68;

    // Subtle specular reflection of horizon bloom along the dark floor
    float floorNoise = 0.88 + 0.12 * noise(vec2(g.x * 1.4, g.y * 0.4));
    groundCol += vec3(0.06, 0.22, 0.34) * exp(-z * 0.22) * glowReach * floorNoise * 0.34;
  }

  vec3 col = mix(groundCol, skyCol, above);
  col += horizonGlow;

  // Crisp delicate horizon hairline
  float hairline = exp(-abs(p.y) * mix(160.0, 130.0, portrait)) * (0.45 + 0.55 * centerPool);
  col += vec3(0.38, 0.78, 0.92) * hairline * 0.42 * pulse;

  float vig = 1.0 - 0.26 * dot(uv - 0.5, uv - 0.5);
  fragColor = vec4(finish(col * vig), 1.0);
}
`,
  },
];

export const SCENES: SceneMeta[] = SCENE_DEFS.map(({ id, name, description }) => ({
  id,
  name,
  description,
}));

const SCENE_MAP = new Map<string, SceneDefinition>(
  SCENE_DEFS.map((scene) => [scene.id, scene])
);

const CONTEXT_ATTRIBUTES: WebGLContextAttributes = {
  alpha: false,
  antialias: false,
  depth: false,
  stencil: false,
  preserveDrawingBuffer: false,
  powerPreference: "low-power",
};

const MAX_DPR = 1.5;
const MIN_FRAME_MS = 1000 / 62; // ~60fps cap with small jitter margin for 60Hz panels
const INITIAL_TIME_SEC = 12.0;

function compileProgram(
  gl: WebGL2RenderingContext,
  vertexSrc: string,
  fragmentSrc: string
): WebGLProgram | null {
  const compile = (type: number, source: string): WebGLShader | null => {
    const shader = gl.createShader(type);
    if (!shader) return null;
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
      console.error("[parallax-live] shader compile error:", gl.getShaderInfoLog(shader));
      gl.deleteShader(shader);
      return null;
    }
    return shader;
  };

  const vs = compile(gl.VERTEX_SHADER, vertexSrc);
  const fs = compile(gl.FRAGMENT_SHADER, fragmentSrc);
  if (!vs || !fs) {
    if (vs) gl.deleteShader(vs);
    if (fs) gl.deleteShader(fs);
    return null;
  }

  const program = gl.createProgram();
  if (!program) {
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    return null;
  }

  gl.attachShader(program, vs);
  gl.attachShader(program, fs);
  gl.linkProgram(program);
  gl.deleteShader(vs);
  gl.deleteShader(fs);

  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    console.error("[parallax-live] program link error:", gl.getProgramInfoLog(program));
    gl.deleteProgram(program);
    return null;
  }

  return program;
}

function mountFallback(canvas: HTMLCanvasElement, gradient: string): SceneHandle {
  const prevBackground = canvas.style.background;
  canvas.style.background = gradient;
  let disposed = false;
  return {
    setActive() {},
    dispose() {
      if (disposed) return;
      disposed = true;
      canvas.style.background = prevBackground;
    },
  };
}

export function mountScene(canvas: HTMLCanvasElement, id: string, span?: SpanView): SceneHandle {
  const scene = SCENE_MAP.get(id);
  if (!scene) {
    console.error(`[parallax-live] unknown scene id: "${id}"`);
    return { setActive() {}, dispose() {} };
  }

  const gl = canvas.getContext("webgl2", CONTEXT_ATTRIBUTES);
  if (!gl) {
    console.warn("[parallax-live] WebGL2 unavailable, using static gradient fallback");
    return mountFallback(canvas, scene.fallbackGradient);
  }

  const fragmentSrc = `${COMMON_GLSL}\n${scene.fragmentBody}`;
  let program: WebGLProgram | null = null;
  let vao: WebGLVertexArrayObject | null = null;
  let uTimeLoc: WebGLUniformLocation | null = null;
  let uResLoc: WebGLUniformLocation | null = null;
  let uOffsetLoc: WebGLUniformLocation | null = null;

  const initPipeline = (): boolean => {
    program = compileProgram(gl, VERTEX_SHADER, fragmentSrc);
    if (!program) return false;
    vao = gl.createVertexArray();
    uTimeLoc = gl.getUniformLocation(program, "u_time");
    uResLoc = gl.getUniformLocation(program, "u_span_res");
    uOffsetLoc = gl.getUniformLocation(program, "u_span_offset");
    return true;
  };

  if (!initPipeline()) {
    return mountFallback(canvas, scene.fallbackGradient);
  }

  let disposed = false;
  let contextLost = false;
  let hostActive = true;
  let rafId = 0;
  let elapsed = INITIAL_TIME_SEC;
  let lastDrawMs = 0;

  const motionQuery =
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia("(prefers-reduced-motion: reduce)")
      : null;

  const isReducedMotion = (): boolean => Boolean(motionQuery?.matches);

  const syncSize = (): boolean => {
    const rect = canvas.getBoundingClientRect();
    const cssW = rect.width > 0 ? rect.width : canvas.clientWidth || canvas.width || 240;
    const cssH = rect.height > 0 ? rect.height : canvas.clientHeight || canvas.height || 135;
    const dpr = Math.min(window.devicePixelRatio || 1, MAX_DPR);
    const width = Math.max(1, Math.round(cssW * dpr));
    const height = Math.max(1, Math.round(cssH * dpr));
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
      return true;
    }
    return false;
  };

  const drawFrame = () => {
    if (disposed || contextLost || !program) return;
    const w = gl.drawingBufferWidth;
    const h = gl.drawingBufferHeight;
    if (w <= 0 || h <= 0) return;

    gl.viewport(0, 0, w, h);
    gl.useProgram(program);
    if (vao) gl.bindVertexArray(vao);
    let res = [w, h], offset = [0, 0];
    if (span) {
      // Drawing-buffer pixels per physical pixel; GL's y runs bottom-up, the OS's top-down.
      const kx = w / span.monW, ky = h / span.monH;
      res = [span.width * kx, span.height * ky];
      offset = [span.x * kx, (span.height - (span.y + span.monH)) * ky];
      elapsed = INITIAL_TIME_SEC + (Date.now() - span.epochMs) / 1000;
    }
    if (uTimeLoc) gl.uniform1f(uTimeLoc, elapsed);
    if (uResLoc) gl.uniform2f(uResLoc, res[0], res[1]);
    if (uOffsetLoc) gl.uniform2f(uOffsetLoc, offset[0], offset[1]);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
    if (vao) gl.bindVertexArray(null);
  };

  const canRun = (): boolean => !disposed && !contextLost && hostActive && !document.hidden && !isReducedMotion();

  const stopLoop = () => {
    if (rafId !== 0) {
      cancelAnimationFrame(rafId);
      rafId = 0;
    }
  };

  const tick = (now: number) => {
    rafId = 0;
    if (!canRun()) {
      return;
    }
    if (lastDrawMs > 0 && now - lastDrawMs < MIN_FRAME_MS) {
      rafId = requestAnimationFrame(tick);
      return;
    }
    if (lastDrawMs > 0 && !span) {
      elapsed += Math.min((now - lastDrawMs) / 1000, 0.1);
    }
    lastDrawMs = now;
    drawFrame();
    rafId = requestAnimationFrame(tick);
  };

  const schedule = () => {
    if (!canRun()) {
      stopLoop();
      return;
    }
    if (rafId === 0) {
      lastDrawMs = 0;
      rafId = requestAnimationFrame(tick);
    }
  };

  const onVisibilityChange = () => {
    if (!canRun()) {
      stopLoop();
    } else {
      drawFrame();
      schedule();
    }
  };

  const onMotionChange = () => {
    if (isReducedMotion()) {
      stopLoop();
      drawFrame();
    } else {
      schedule();
    }
  };

  const onResize = () => {
    if (disposed || contextLost) return;
    if (syncSize()) {
      drawFrame();
    }
  };

  const onContextLost = (event: Event) => {
    event.preventDefault();
    contextLost = true;
    stopLoop();
    program = null;
    vao = null;
    uTimeLoc = null;
    uResLoc = null;
    uOffsetLoc = null;
  };

  const onContextRestored = () => {
    if (disposed) return;
    contextLost = false;
    if (initPipeline()) {
      syncSize();
      drawFrame();
      schedule();
    }
  };

  let resizeObserver: ResizeObserver | null = null;
  if (typeof ResizeObserver !== "undefined") {
    resizeObserver = new ResizeObserver(onResize);
    resizeObserver.observe(canvas);
  } else {
    window.addEventListener("resize", onResize);
  }

  document.addEventListener("visibilitychange", onVisibilityChange);
  motionQuery?.addEventListener("change", onMotionChange);
  canvas.addEventListener("webglcontextlost", onContextLost);
  canvas.addEventListener("webglcontextrestored", onContextRestored);

  syncSize();
  drawFrame();
  schedule();

  return {
    setActive(active: boolean) {
      if (hostActive === active) return;
      hostActive = active;
      onVisibilityChange();
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      stopLoop();
      if (resizeObserver) {
        resizeObserver.disconnect();
        resizeObserver = null;
      } else {
        window.removeEventListener("resize", onResize);
      }
      document.removeEventListener("visibilitychange", onVisibilityChange);
      motionQuery?.removeEventListener("change", onMotionChange);
      canvas.removeEventListener("webglcontextlost", onContextLost);
      canvas.removeEventListener("webglcontextrestored", onContextRestored);
      if (!contextLost && !gl.isContextLost()) {
        if (vao) gl.deleteVertexArray(vao);
        if (program) gl.deleteProgram(program);
        // Release the context now: the UI re-renders with fresh canvases, and
        // waiting for GC exhausts WebView2's ~16-context limit.
        gl.getExtension("WEBGL_lose_context")?.loseContext();
      }
      vao = null;
      program = null;
      uTimeLoc = null;
      uResLoc = null;
      uOffsetLoc = null;
    },
  };
}
