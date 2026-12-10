// docs/banner-scene.cjs — source scene for docs/banner-dark.svg and docs/banner-light.svg
// Rebuild with: node .agents/skills/readme-banner/scripts/build.cjs docs/banner-scene.cjs --out <out> --formats svg,html

module.exports = ({ draw: d }) => {
  const palettes = {
    dark: {
      id: 'banner-dark',
      label: 'TokyoNight Dark',
      bg: '#16161e',
      surface: '#1a1b26',
      surfaceAlt: '#1f2335',
      surfaceBack: '#1b1e2e',
      border: '#292e42',
      borderStrong: '#3b4261',
      dot: '#292e42',
      ink: '#c0caf5',
      muted: '#787c99',
      subtle: '#9aa5ce',
      indigo: '#7aa2f7',
      cyan: '#7dcfff',
      emerald: '#9ece6a',
      indigoBg: '#222a45',
      cyanBg: '#1c2f40',
      emeraldBg: '#1e3028',
    },
    light: {
      id: 'banner-light',
      label: 'Crisp Slate Light',
      bg: '#f8fafc',
      surface: '#ffffff',
      surfaceAlt: '#f1f5f9',
      surfaceBack: '#e2e8f0',
      border: '#cbd5e1',
      borderStrong: '#94a3b8',
      dot: '#cbd5e1',
      ink: '#0f172a',
      muted: '#64748b',
      subtle: '#475569',
      indigo: '#4f46e5',
      cyan: '#0284c7',
      emerald: '#059669',
      indigoBg: '#eef2ff',
      cyanBg: '#e0f2fe',
      emeraldBg: '#ecfdf5',
    },
  };

  function makeVariant(p) {
    const patId = `dots-${p.id}`;
    const background =
      `<defs><pattern id="${patId}" width="28" height="28" patternUnits="userSpaceOnUse">` +
      `<circle cx="14" cy="14" r="1" fill="${p.dot}" opacity="0.55"/></pattern></defs>` +
      `<rect x="1" y="1" width="1678" height="638" rx="24" fill="${p.bg}" stroke="${p.border}" stroke-width="2"/>` +
      `<rect x="1" y="1" width="1678" height="638" rx="24" fill="url(#${patId})"/>`;

    // Left-to-right product loop on the right (x: 650..1606)
    const art =
      // Title underline accent
      d.path('M76 294 Q198 301 328 293', { color: p.indigo, width: 14, opacity: 0.45 }) +
      // Left-right subtle divider
      `<line x1="606" y1="96" x2="606" y2="544" stroke="${p.border}" stroke-width="2"/>` +

      // 1) Repeated MCP trajectory stack (3x runs)
      `<rect x="650" y="124" width="326" height="352" rx="18" fill="${p.surfaceBack}" stroke="${p.border}" stroke-width="2"/>` +
      `<rect x="664" y="138" width="326" height="352" rx="18" fill="${p.surfaceAlt}" stroke="${p.border}" stroke-width="2"/>` +
      `<rect x="678" y="152" width="326" height="352" rx="18" fill="${p.surface}" stroke="${p.borderStrong}" stroke-width="2.4"/>` +
      // Card header strip
      `<line x1="678" y1="204" x2="1004" y2="204" stroke="${p.border}" stroke-width="1.5"/>` +
      `<circle cx="704" cy="178" r="5" fill="${p.indigo}"/>` +
      `<circle cx="722" cy="178" r="5" fill="${p.cyan}"/>` +
      `<circle cx="740" cy="178" r="5" fill="${p.emerald}"/>` +
      `<rect x="904" y="165" width="82" height="26" rx="13" fill="${p.indigoBg}" stroke="${p.indigo}" stroke-width="1.4"/>` +

      // Three MCP tool-call steps inside the trace card
      `<rect x="704" y="226" width="274" height="58" rx="12" fill="${p.surfaceAlt}" stroke="${p.indigo}" stroke-width="1.8"/>` +
      `<circle cx="730" cy="255" r="7" fill="${p.indigo}"/>` +
      d.path('M841 288 L841 312 M834 305 L841 313 L848 305', { color: p.muted, width: 2.2 }) +

      `<rect x="704" y="318" width="274" height="58" rx="12" fill="${p.surfaceAlt}" stroke="${p.cyan}" stroke-width="1.8"/>` +
      `<circle cx="730" cy="347" r="7" fill="${p.cyan}"/>` +
      d.path('M841 380 L841 404 M834 397 L841 405 L848 397', { color: p.muted, width: 2.2 }) +

      `<rect x="704" y="410" width="274" height="58" rx="12" fill="${p.surfaceAlt}" stroke="${p.emerald}" stroke-width="1.8"/>` +
      `<circle cx="730" cy="439" r="7" fill="${p.emerald}"/>` +

      // Arrow 1: trace stack -> skillc JIT
      d.arrow({ from: [1018, 326], to: [1082, 326], width: 3.2, head: 14, color: p.indigo }) +

      // 2) skillc Trace-JIT compiler tile
      `<rect x="1094" y="232" width="172" height="188" rx="22" fill="${p.indigoBg}" stroke="${p.indigo}" stroke-width="2.8"/>` +
      // Minimal compiler chip emblem
      `<rect x="1152" y="256" width="56" height="56" rx="14" fill="${p.surface}" stroke="${p.cyan}" stroke-width="2.2"/>` +
      `<path d="M1169 273 L1182 284 L1169 295 M1184 295 L1196 295" fill="none" stroke="${p.indigo}" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"/>` +
      // Spark accent lines above compiler tile
      d.path('M1180 218 L1180 202 M1154 222 L1144 208 M1206 222 L1216 208', { color: p.cyan, width: 2.4 }) +

      // Arrow 2: skillc JIT -> sandboxed .wasm artifact
      d.arrow({ from: [1278, 326], to: [1342, 326], width: 3.2, head: 14, color: p.emerald }) +

      // 3) Sandboxed Wasm output card
      `<rect x="1354" y="152" width="256" height="352" rx="20" fill="${p.surface}" stroke="${p.emerald}" stroke-width="2.6"/>` +
      // Top pill: wasmtime sandbox
      `<rect x="1386" y="174" width="192" height="34" rx="17" fill="${p.emeraldBg}" stroke="${p.emerald}" stroke-width="1.6"/>` +
      // Shield + check icon
      `<path d="M1482 228 L1516 242 V269 C1516 292 1500 310 1482 318 C1464 310 1448 292 1448 269 V242 Z" fill="${p.cyanBg}" stroke="${p.cyan}" stroke-width="2.6" stroke-linejoin="round"/>` +
      `<path d="M1467 272 L1478 283 L1499 260" fill="none" stroke="${p.emerald}" stroke-width="3.6" stroke-linecap="round" stroke-linejoin="round"/>` +
      // Divider inside output card
      `<line x1="1380" y1="398" x2="1584" y2="398" stroke="${p.border}" stroke-width="1.5"/>` +
      // Bottom safety chip: #![forbid(unsafe_code)]
      `<rect x="1374" y="420" width="216" height="58" rx="12" fill="${p.surfaceAlt}" stroke="${p.borderStrong}" stroke-width="1.6"/>`;

    const labels = [
      // Left column: eyebrow, title, promise, support
      { text: 'MCP Trace-JIT Compiler', x: 76, y: 120, w: 460, h: 42, size: 22, color: p.cyan },
      { text: 'skillc', x: 72, y: 164, w: 460, h: 148, size: 112, bold: true, letterSpacing: -3, color: p.ink },
      { text: 'Repeated MCP chains\ncompiled to WebAssembly.', x: 76, y: 332, w: 500, h: 98, size: 30, lineHeight: 1.28, color: p.ink },
      { text: 'Deterministic replay  ·  Zero unsafe', x: 76, y: 454, w: 495, h: 42, size: 21, color: p.muted },

      // Right diagram: trace stack card
      { text: '3x runs', x: 904, y: 165, w: 82, h: 26, size: 16, bold: true, align: 'center', color: p.indigo },
      { text: 'Wiretap', x: 752, y: 162, w: 140, h: 32, size: 19, color: p.subtle },
      { text: 'github / create_issue', x: 748, y: 235, w: 220, h: 40, size: 19, color: p.ink },
      { text: 'postgres / insert_row', x: 748, y: 327, w: 220, h: 40, size: 19, color: p.ink },
      { text: 'slack / post_message', x: 748, y: 419, w: 220, h: 40, size: 19, color: p.ink },
      { text: 'github -> postgres -> slack', x: 644, y: 522, w: 396, h: 40, size: 20, align: 'center', color: p.subtle },

      // Compiler tile & arrow captions
      { text: 'JIT', x: 1018, y: 284, w: 64, h: 30, size: 18, align: 'center', color: p.indigo },
      { text: 'skillc', x: 1104, y: 328, w: 152, h: 46, size: 34, bold: true, align: 'center', color: p.ink },
      { text: 'Trace -> IR', x: 1104, y: 376, w: 152, h: 32, size: 18, align: 'center', color: p.cyan },
      { text: 'verify', x: 1272, y: 284, w: 76, h: 30, size: 18, align: 'center', color: p.emerald },

      // Wasmtime sandbox artifact card
      { text: 'wasmtime sandbox', x: 1386, y: 174, w: 192, h: 34, size: 17, bold: true, align: 'center', color: p.emerald },
      { text: '724B .wasm', x: 1368, y: 332, w: 228, h: 52, size: 32, bold: true, align: 'center', color: p.ink },
      { text: '#![forbid(unsafe_code)]', x: 1378, y: 422, w: 208, h: 30, size: 16, bold: true, align: 'center', color: p.cyan },
      { text: 'BLAKE3  ·  no WASI', x: 1378, y: 450, w: 208, h: 24, size: 14, align: 'center', color: p.muted },
      { text: 'Sandboxed fast-path skill', x: 1344, y: 522, w: 276, h: 40, size: 20, align: 'center', color: p.subtle },
    ];

    return {
      id: p.id,
      label: p.label,
      title: 'skillc — Trace-JIT compiler for MCP agent tool trajectories',
      description: 'Repeated MCP tool trajectories (github -> postgres -> slack) compile through skillc into a verified, sandboxed 724B .wasm skill with #![forbid(unsafe_code)].',
      width: 1680,
      height: 640,
      background,
      art,
      labels,
    };
  }

  return {
    title: 'skillc README banners (dark and light)',
    sources: [
      'Content: README.md and crates/skillc-cli/src/demo.rs (724B compiled .wasm module, github -> postgres -> slack trajectory, #![forbid(unsafe_code)] across workspace crates).',
      'Banner layout and outlined Comic Relief lettering generated with the Readme-Banner skill (OFL-1.1).',
    ],
    variants: [makeVariant(palettes.dark), makeVariant(palettes.light)],
  };
};
