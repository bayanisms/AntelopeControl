/* Procedural plugin faceplates. Panels, controls and meters are drawn from the protocol
   field list and the stock meter catalog, so every field stays reachable and no artwork
   files are needed. The display name is the only identity shown on a panel. */
(() => {
  'use strict';

  const CELL_W = 76;
  const CELL_H = 88;
  const HEADER_H = 42;
  const FOOT_H = 14;
  const MARGIN = 12;
  const GAP = 8;
  const SECTION_PAD = 6;
  const SECTION_TOP = 18;
  const SECTION_BOTTOM = 6;
  const MIN_WIDTH = 360;
  const MAX_WIDTH = 1100;
  const ONE_ROW_LIMIT = 8;
  const NEEDLE_W = 190;
  const NEEDLE_MAX_H = 126;
  const NEEDLE_SWEEP = 42;
  const NEEDLE_DROP = 20;
  const BAR_W = 44;
  const REELS_W = 124;

const ENGRAVED = "Copperplate,'Copperplate Gothic Light',Georgia,serif";
const GILL = "'Gill Sans','Gill Sans MT',Calibri,sans-serif";
const HELV = "'Helvetica Neue',Helvetica,Arial,sans-serif";
const DIN = "'DIN Alternate','DIN Condensed',Bahnschrift,'Arial Narrow',sans-serif";
const FUTURA = "Futura,'Century Gothic',sans-serif";
const AVENIR = "'Avenir Next Condensed','Avenir Next','Arial Narrow',sans-serif";
const RED_LAMP = '#e5382c';
const AMBER_LAMP = '#f0a030';

// [face, edge, pointer]
const KNOBS = {
  black: ['#4a4b50', '#0f0f11', '#f1ece0'],
  grey: ['#a7a9ab', '#55575a', '#17181a'],
  white: ['#eee9dc', '#9d968a', '#17181a'],
  cream: ['#efe3c8', '#a08f70', '#2a2118'],
  red: ['#c9483e', '#6a1a15', '#fbf3ea'],
  blue: ['#5f86ad', '#233a58', '#f4f1ea'],
  green: ['#3f9064', '#174a30', '#f4f1ea'],
  gold: ['#e3c37a', '#7f6026', '#231a08'],
  orange: ['#e08a3a', '#8a4a10', '#17120a'],
  pink: ['#d2789a', '#7a3552', '#17120e'],
  brown: ['#8a5f42', '#43291a', '#f4ead4']
};
// Section colours of a large-format strip; anything else takes the plugin's own knob colour.
const STRIP_COLOURS = { HF: 'red', HMF: 'green', LMF: 'blue', FILTER: 'white', OUTPUT: 'grey', COMPRESSOR: 'blue', EXPANDER: 'green' };

// [dial, printing, lamp glow]
const VU_FACES = {
  cream: ['#f1e6c6', '#2a241a', 'rgba(255,196,96,.38)'],
  amber: ['#e9c77d', '#2a1c0a', 'rgba(255,160,50,.5)'],
  white: ['#efeee8', '#1c1c1e', 'rgba(255,240,200,.25)']
};

// [baseFrequency, octaves, relief]; each finish is rendered once per plate colour.
const FINISH = {
  hammer: ['.1', 3, 1.1],
  wrinkle: ['.22', 2, 1.4],
  paint: ['.8', 2, .22],
  anodized: ['1.1', 1, .12],
  tolex: ['.35', 3, 1.2],
  brushed: ['.004 .9', 2, .5]
};
const TILE = 512;
const tiles = new Map();

const LOOK = {
  finish: 'anodized', font: AVENIR, knob: 'machined', toggle: 'push', zones: 'rule', lamp: AMBER_LAMP, vu: 'cream',
  roles: null, numerals: false, nameplate: false, header: null, zoneFill: null, squeeze: 10
};
const FAMILIES = {
  tubeEq: { finish: 'hammer', font: ENGRAVED, knob: 'pointer', toggle: 'bat', numerals: true, nameplate: true, lamp: RED_LAMP, squeeze: 8 },
  console: { finish: 'paint', font: GILL, knob: 'taper', toggle: 'bat', roles: 'console' },
  module: { finish: 'brushed', font: FUTURA, knob: 'fluted', zones: 'plate' },
  strip: { finish: 'paint', font: HELV, knob: 'cap', zones: 'band', roles: 'strip' },
  cassette: { finish: 'paint', font: DIN, knob: 'fluted', zones: 'plate' },
  fet: { finish: 'anodized', font: HELV, knob: 'skirt', vu: 'white' },
  broadcast: { finish: 'wrinkle', font: ENGRAVED, knob: 'pointer', toggle: 'bat', numerals: true, nameplate: true, vu: 'amber', squeeze: 8 },
  boutique: { finish: 'hammer', font: HELV, knob: 'pointer', toggle: 'bat' },
  rack: {},
  amp: { finish: 'tolex', font: FUTURA, toggle: 'bat', nameplate: true, header: 'grille' },
  cabinet: { finish: 'grille', zones: 'plate', zoneFill: '#1d1a17', nameplate: true },
  deck: { finish: 'brushed', font: HELV, knob: 'skirt' }
};

// [plate, accent, knob colour, family, overrides]
const THEMES = {
  1: ['#26282c', '#57b6c9', 'black', 'rack'],
  2: ['#202327', '#e0a040', 'black', 'rack'],
  3: ['#241f1a', '#d9a54a', 'gold', 'amp'],
  4: ['#332a22', '#c98f4e', 'black', 'cabinet'],
  5: ['#3f5367', '#e8c46a', 'black', 'tubeEq'],
  6: ['#3f5367', '#e8c46a', 'black', 'tubeEq'],
  7: ['#5a6b7a', '#f0c419', 'red', 'console'],
  8: ['#6f7477', '#7a1d18', 'black', 'module'],
  9: ['#17181a', '#c8ccd0', 'black', 'fet'],
  11: ['#5d6469', '#f0d9a0', 'black', 'tubeEq'],
  12: ['#39434d', '#e0a040', 'black', 'console', { finish: 'hammer', knob: 'fluted', roles: null }],
  13: ['#6b7063', '#6b2a1c', 'black', 'cassette'],
  14: ['#516470', '#10262e', 'black', 'tubeEq'],
  15: ['#8f8f83', '#6b2a1c', 'black', 'cassette'],
  16: ['#3c3d40', '#2a0f1a', 'pink', 'strip'],
  17: ['#3c3d40', '#2b1400', 'orange', 'strip'],
  18: ['#3c3d40', '#e5483d', 'black', 'strip'],
  19: ['#3c3d40', '#e8c58a', 'brown', 'strip'],
  20: ['#a09b88', '#6b2a1c', 'black', 'cassette'],
  21: ['#b6b2a2', '#7a1d18', 'black', 'cassette'],
  22: ['#a8a89c', '#e8c46a', 'black', 'cassette'],
  23: ['#56595a', '#ffe9b0', 'black', 'strip'],
  24: ['#5a6b7a', '#f0c419', 'red', 'console'],
  25: ['#5a6b7a', '#f0c419', 'red', 'console'],
  26: ['#2f3439', '#7fc4d9', 'black', 'strip'],
  27: ['#2a2d31', '#6fc48a', 'black', 'rack'],
  28: ['#6f7477', '#7a1d18', 'black', 'module'],
  29: ['#2a2d31', '#e0a040', 'black', 'rack'],
  30: ['#8d9294', '#e0a040', 'black', 'boutique'],
  31: ['#5f6b5f', '#f3e3b8', 'black', 'broadcast'],
  32: ['#a6a9a8', '#e5483d', 'black', 'fet'],
  33: ['#1a1c1f', '#e0a040', 'black', 'rack'],
  34: ['#7d8278', '#7a1d18', 'black', 'broadcast'],
  35: ['#546a78', '#f3e3b8', 'black', 'broadcast'],
  36: ['#5a6264', '#10262e', 'black', 'broadcast'],
  37: ['#b7babd', '#7a1d18', 'black', 'fet'],
  38: ['#5b5f5c', '#e8c46a', 'black', 'broadcast'],
  39: ['#20242a', '#57b6c9', 'black', 'rack'],
  41: ['#6a6e6e', '#f3e3b8', 'black', 'broadcast'],
  42: ['#1f2328', '#e5483d', 'black', 'rack'],
  43: ['#8d9294', '#e0a040', 'black', 'boutique'],
  44: ['#1c1d1f', '#e0a040', 'black', 'fet'],
  45: ['#5a6b7a', '#f0c419', 'red', 'console'],
  46: ['#b4b6b6', '#d9a54a', 'black', 'deck'],
  47: ['#3e4a43', '#10262e', 'black', 'broadcast'],
  48: ['#5b5f5c', '#e8c46a', 'black', 'broadcast'],
  50: ['#5a6b7a', '#f0c419', 'red', 'console'],
  51: ['#22262b', '#e0a040', 'black', 'rack'],
  63: ['#2f3032', '#7fc4d9', 'black', 'strip'],
  64: ['#2a2b2d', '#e5483d', 'black', 'strip'],
  77: ['#8d9294', '#e0a040', 'black', 'boutique']
};
const DEFAULT_THEME = ['#2a2c31', '#c9a45f', 'black', 'rack'];

  const GR_NEEDLE = [{ kind: 'needle', source: 'gain_reduction', title: 'GAIN REDUCTION', sweep: 'down' }];
  const GR_BAR = [{ kind: 'bar', source: 'gain_reduction', title: 'GR', fill: 'down' }];
  const METERS = {
    2: [{ kind: 'bar', source: 'gain_reduction', title: 'COMP', fill: 'down' }],
    9: GR_NEEDLE,
    27: GR_BAR,
    29: GR_NEEDLE,
    30: GR_NEEDLE,
    31: GR_NEEDLE,
    32: GR_NEEDLE,
    33: GR_NEEDLE,
    34: GR_NEEDLE,
    35: GR_NEEDLE,
    36: GR_NEEDLE,
    37: GR_NEEDLE,
    38: GR_NEEDLE,
    41: GR_NEEDLE,
    42: [
      { kind: 'ladder', source: 'gain_reduction', title: 'GR', leds: 16 },
      { kind: 'clip', source: 'peakmeter', title: 'CLIP' }
    ],
    46: [
      { kind: 'reels', source: 'peakmeter', title: 'TAPE' },
      { kind: 'needle', source: 'peakmeter', title: 'VU', sweep: 'up', tape: true }
    ],
    50: GR_BAR,
    51: GR_BAR,
    63: GR_BAR,
    64: [
      { kind: 'ladder', source: 'gain_reduction', title: 'GR', leds: 5, flip: true },
      { kind: 'ladder', source: 'exp_meter', title: 'EXP', leds: 5, flip: true }
    ]
  };
  // Types whose peak signal is already spoken for by a clip lamp or a tape needle.
  const NO_PEAK_BAR = new Set([42, 46]);
  const PEAK_BAR = { kind: 'bar', source: 'peakmeter', title: 'PEAK', fill: 'up' };

  const OUTPUTS = new Set(['level', 'output', 'out_vol', 'trim', 'makeup_gain', 'output_gain', 'drywet']);
  const BANDS = ['lf_boost', 'lf_drop', 'hf_boost', 'hf_drop', 'mic_a', 'mic_b', 'lo_mid', 'hi_mid', 'lmid', 'hmid', 'lmf', 'hmf', 'comp', 'exp', 'low', 'mid', 'high', 'hi', 'lf', 'mf', 'hf', 'bass', 'peak', 'pres'];
  const SECTION_OF = { bandpass: 'mid', comp_on: 'main', hi_q: 'high' };
  const SECTIONS = {
    filter: [0, 'FILTER'],
    bass: [10, 'BASS'], low: [10, 'LOW'], lf: [10, 'LF'], lf_boost: [11, 'LF BOOST'], lf_drop: [12, 'LF ATTEN'],
    lmid: [20, 'LO MID'], lo_mid: [20, 'LO MID'], lmf: [20, 'LMF'],
    mid: [30, 'MID'], mf: [30, 'MF'], peak: [30, 'PEAK'], pres: [32, 'PRESENCE'],
    hmid: [40, 'HI MID'], hi_mid: [40, 'HI MID'], hmf: [40, 'HMF'],
    high: [50, 'HIGH'], hi: [50, 'HIGH'], hf: [50, 'HF'], hf_boost: [51, 'HF BOOST'], hf_drop: [52, 'HF ATTEN'],
    mic_a: [60, 'MIC A'], mic_b: [61, 'MIC B'],
    comp: [62, 'COMPRESSOR'], exp: [63, 'EXPANDER'],
    main: [70, ''],
    output: [80, 'OUTPUT']
  };
  const LABELS = {
    low_cut_enable: 'LO CUT ON', hi_cut_enable: 'HI CUT ON', hpf_switch: 'HPF', high_pass: 'HPF', low_pass: 'LPF',
    high_pass_filter: 'HPF', band_pass_filter: 'BPF', shelf_filter: 'SHELF', sc_filter: 'SC HPF',
    hpf_cutfreq: 'HPF', lpf_cutfreq: 'LPF', low_cut: 'LO CUT', hi_cut: 'HI CUT', lf_cut: 'LF CUT', hf_cut: 'HF CUT',
    midfreq: 'MID FREQ', mic_45_deg_level: '45° MIC', rear_mic_level: 'REAR MIC', out_vol: 'VOLUME',
    makeup_gain: 'MAKEUP', output_gain: 'OUTPUT', drywet: 'DRY/WET', q_factor: 'Q', crit_f: 'FREQ',
    knee_width: 'KNEE', filter_type: 'FILTER', wd_control: 'WIDTH', threshold_lim: 'LIM THRESH',
    release_lim: 'LIM REL', comp_on: 'COMP', limiter_on: 'LIMITER', british_mode: 'BRITISH', time_const: 'TIME',
    atten_sel: 'ATTEN', tape_type: 'TAPE', meter_select: 'METER', auto_fade: 'AUTO FADE', dyn_sc: 'DYN SC',
    pre_dyn: 'PRE DYN', comp_att: 'FAST ATK', exp_att: 'FAST ATK', exp_gate: 'GATE', bandpass: 'BANDPASS'
  };
  const WORDS = {
    qual: 'Q', q: 'Q', release: 'REL', attack: 'ATK', threshold: 'THRESH', thres: 'THRESH', recovery: 'REC',
    compression: 'COMP', phase_inv: 'PHASE', model: 'MODEL', switch: 'ON', on: 'ON'
  };

  const clamp = (value, low, high) => Math.max(low, Math.min(high, value));
  const xml = value => String(value).replace(/[&<>"']/g, char => `&#${char.charCodeAt(0)};`);
  function lightness(hex) {
    const n = parseInt(hex.slice(1), 16);
    return (0.299 * (n >> 16) + 0.587 * ((n >> 8) & 255) + 0.114 * (n & 255)) / 255;
  }

function theme(typeId) {
  const [panel, accent, colour, family, extra] = THEMES[typeId] || DEFAULT_THEME;
  const [face, edge, pointer] = KNOBS[colour];
  const light = lightness(panel) > 0.45;
  return {
    ...LOOK,
    ...FAMILIES[family],
    ...extra,
    id: Number(typeId) || 0,
    panel, accent, colour, face, edge, pointer, light,
    ink: light ? '#17181a' : '#f2efe8',
    dim: light ? 'rgba(23,24,26,.68)' : 'rgba(242,239,232,.64)',
    frame: light ? 'rgba(0,0,0,.26)' : 'rgba(255,255,255,.16)',
    well: light ? 'rgba(0,0,0,.07)' : 'rgba(0,0,0,.24)',
    track: light ? 'rgba(0,0,0,.2)' : 'rgba(255,255,255,.16)'
  };
}
function themeVars(t) {
  const [dial, printing, glow] = VU_FACES[t.vu];
  return `--fp-ink:${t.ink};--fp-dim:${t.dim};--fp-accent:${t.accent};--fp-pointer:${t.pointer};--fp-track:${t.track};--fp-frame:${t.frame};--fp-font:${t.font};--fp-lamp:${t.lamp};--fp-vu:${dial};--fp-vu-ink:${printing};--fp-vu-glow:${glow}`;
}

  function sectionOf(field) {
    const name = field.name;
    if (SECTION_OF[name]) return SECTION_OF[name];
    if (/cut|pass|hpf|lpf|_filter/.test(name)) return 'filter';
    if (OUTPUTS.has(name) || (name === 'gain' && field.min < 0)) return 'output';
    return BANDS.find(band => name.startsWith(`${band}_`)) || 'main';
  }
  function labelFor(field, section) {
    if (LABELS[field.name]) return LABELS[field.name];
    const rest = SECTIONS[section]?.[1] && field.name.startsWith(`${section}_`) ? field.name.slice(section.length + 1) : field.name;
    return (WORDS[rest] || rest.replaceAll('_', ' ')).toUpperCase();
  }
  function widgetFor(field) {
    const integer = field.type !== 'float';
    const range = field.max - field.min;
    if (integer && range <= 1) return 'switch';
    if (integer && range <= 12) return 'stepped';
    return 'knob';
  }
  // The value a bipolar arc grows out of: zero, or the detented centre of a boost/cut gain.
  function originFor(field) {
    if (field.min < 0 && field.max > 0) return 0;
    const middle = (field.min + field.max) / 2;
    if (/(_gain|^trim)$/.test(field.name) && Math.abs(Number(field.default) - middle) <= 1) return Number(field.default);
    return null;
  }
  function metersFor(typeId) {
    const list = [...(METERS[typeId] || [])];
    if (!NO_PEAK_BAR.has(typeId)) list.push(PEAK_BAR);
    return list;
  }
  function meterWidth(meter) {
    if (meter.kind === 'needle') return NEEDLE_W;
    return meter.kind === 'reels' ? REELS_W : BAR_W;
  }

  function layout(typeId, fields, name) {
    const id = Number(typeId);
    const groups = new Map();
    for (const field of fields) {
      const section = sectionOf(field);
      if (!groups.has(section)) groups.set(section, []);
      groups.get(section).push(field);
    }
    const ordered = [...groups.entries()].sort((a, b) => SECTIONS[a[0]][0] - SECTIONS[b[0]][0]);
    const meterSpecs = metersFor(id);
    const metersW = meterSpecs.reduce((sum, meter) => sum + meterWidth(meter) + GAP, 0);
    const sectionW = (count, rows) => Math.ceil(count / rows) * CELL_W + 2 * SECTION_PAD;
    const contentW = rows => metersW + ordered.reduce((sum, [, items]) => sum + sectionW(items.length, rows) + GAP, -GAP);
    let rows = 1;
    while (rows < 4 && (contentW(rows) + 2 * MARGIN > MAX_WIDTH || (rows === 1 && fields.length > ONE_ROW_LIMIT))) rows += 1;

    const sectionH = rows * CELL_H + SECTION_TOP + SECTION_BOTTOM;
    const width = Math.max(MIN_WIDTH, contentW(rows) + 2 * MARGIN);
    const height = HEADER_H + sectionH + FOOT_H;
    let x = (width - contentW(rows)) / 2;

    const meters = meterSpecs.map(meter => {
      const w = meterWidth(meter);
      const h = meter.kind === 'needle' ? Math.min(sectionH, NEEDLE_MAX_H) : sectionH;
      const placed = { ...meter, x, y: HEADER_H + (sectionH - h) / 2, width: w, height: h };
      x += w + GAP;
      return placed;
    });
    const sections = [];
    const controls = [];
    for (const [key, items] of ordered) {
      const w = sectionW(items.length, rows);
      sections.push({ title: SECTIONS[key][1], x, y: HEADER_H, width: w, height: sectionH });
      items.forEach((field, index) => {
        const col = Math.floor(index / rows);
        const inColumn = col === Math.floor((items.length - 1) / rows) ? items.length - col * rows : rows;
        const widget = widgetFor(field);
        const taper = field.min > 0 && field.max / field.min >= 20 ? 'log' : 'linear';
        controls.push({
          name: field.name,
          label: labelFor(field, key),
          type: widget === 'switch' ? 'switch' : 'knob',
          widget,
          x: x + SECTION_PAD + col * CELL_W,
          y: HEADER_H + SECTION_TOP + (index % rows) * CELL_H + (rows - inColumn) * CELL_H / 2,
          width: CELL_W,
          height: CELL_H,
          origin: originFor(field),
          ticks: widget === 'stepped' ? field.max - field.min + 1 : 0,
          taper,
          section: SECTIONS[key][1]
        });
      });
      x += w + GAP;
    }
    return { typeId: id, name, width, height, theme: theme(id), sections, controls, meters };
  }

  function toRatio(control, value) {
    const v = clamp(Number(value), control.min, control.max);
    if (control.taper === 'log') return Math.log(v / control.min) / Math.log(control.max / control.min);
    return control.max > control.min ? (v - control.min) / (control.max - control.min) : 0;
  }
  function fromRatio(control, ratio) {
    const r = clamp(Number(ratio), 0, 1);
    if (control.taper === 'log') return control.min * Math.pow(control.max / control.min, r);
    return control.min + r * (control.max - control.min);
  }

function dataUri(svg) {
  return `data:image/svg+xml,${encodeURIComponent(svg).replace(/'/g, '%27')}`;
}
function plateTile(t) {
  const key = `${t.finish}${t.panel}`;
  if (tiles.has(key)) return tiles.get(key);
  const [frequency, octaves, relief] = FINISH[t.finish];
  tiles.set(key, dataUri(`<svg xmlns="http://www.w3.org/2000/svg" width="${TILE}" height="${TILE}"><filter id="f" x="0" y="0" width="100%" height="100%" color-interpolation-filters="sRGB"><feTurbulence type="fractalNoise" baseFrequency="${frequency}" numOctaves="${octaves}" seed="7" stitchTiles="stitch"/><feDiffuseLighting surfaceScale="${relief}" diffuseConstant="1.22" lighting-color="${t.panel}"><feDistantLight azimuth="225" elevation="55"/></feDiffuseLighting></filter><rect width="${TILE}" height="${TILE}" filter="url(#f)"/></svg>`));
  return tiles.get(key);
}
function knobColour(control, t) {
  if (t.roles === 'strip') return STRIP_COLOURS[control.section] || t.colour;
  if (t.roles === 'console') {
    if (control.section === 'FILTER') return 'grey';
    return /FREQ|HZ/i.test(control.label) ? 'blue' : 'red';
  }
  return t.colour;
}
function gradients(p, colours, lamp) {
  const knobs = [...new Set(['black', ...colours])].map(name => {
    const [face, edge] = KNOBS[name];
    return `<radialGradient id="${p}-${name}" cx=".38" cy=".3" r=".8"><stop offset="0" stop-color="${face}"/><stop offset="1" stop-color="${edge}"/></radialGradient>`;
  }).join('');
  return `${knobs}<radialGradient id="${p}-shadow"><stop offset=".55" stop-color="#000" stop-opacity=".55"/><stop offset="1" stop-color="#000" stop-opacity="0"/></radialGradient><radialGradient id="${p}-gloss" cx=".36" cy=".28" r=".62"><stop offset="0" stop-color="#fff" stop-opacity=".34"/><stop offset="1" stop-color="#fff" stop-opacity="0"/></radialGradient><linearGradient id="${p}-steel" x2="1" y2="1"><stop offset="0" stop-color="#f2f3f3"/><stop offset=".25" stop-color="#a9acae"/><stop offset=".5" stop-color="#eceded"/><stop offset=".75" stop-color="#8f9294"/><stop offset="1" stop-color="#e1e2e3"/></linearGradient><linearGradient id="${p}-chrome"><stop offset="0" stop-color="#6e7174"/><stop offset=".4" stop-color="#f4f5f5"/><stop offset="1" stop-color="#55585b"/></linearGradient><radialGradient id="${p}-halo"><stop offset="0" stop-color="${lamp}" stop-opacity=".75"/><stop offset="1" stop-color="${lamp}" stop-opacity="0"/></radialGradient><linearGradient id="${p}-p" x2="0" y2="1"><stop offset="0" stop-color="#fff" stop-opacity=".12"/><stop offset=".4" stop-color="#fff" stop-opacity="0"/><stop offset="1" stop-color="#000" stop-opacity=".26"/></linearGradient>`;
}
function screwMarkup(x, y, radius, angle, p) {
  return `<g transform="rotate(${angle} ${x} ${y})"><circle cx="${x}" cy="${y}" r="${radius}" fill="url(#${p}-steel)" stroke="#1a1a1c" stroke-width=".5"/><path d="M${x - radius + .6} ${y}H${x + radius - .6}" stroke="#1a1a1c"/></g>`;
}
function plateScrews(view, p) {
  const { width, height, theme: t } = view;
  return [[12, 12], [width - 12, 12], [12, height - 8], [width - 12, height - 8]].map(([x, y], index) =>
    `<rect x="${x - 7}" y="${y - 4}" width="14" height="8" rx="4" fill="#0a0a0b" opacity=".75"/>${screwMarkup(x, y, 3.6, (t.id * 37 + index * 61) % 180, p)}`).join('');
}
function nameMarkup(view, p) {
  const t = view.theme;
  const name = xml(view.name);
  if (!t.nameplate) {
    return `<text class="afx-fp-name" x="22" y="27.8" style="fill:${t.light ? 'rgba(255,255,255,.5)' : 'rgba(0,0,0,.6)'}">${name}</text><text class="afx-fp-name" x="22" y="27">${name}</text>`;
  }
  const text = view.name.length * 9;
  const width = text + 32;
  return `<rect x="20" y="9" width="${width}" height="24" rx="1.5" fill="url(#${p}-steel)" stroke="#1c1c1e" stroke-width=".6"/><circle cx="26" cy="21" r="1.5" fill="#2a2a2c"/><circle cx="${14 + width}" cy="21" r="1.5" fill="#2a2a2c"/><text class="afx-fp-name plated" x="36" y="26" textLength="${text}" lengthAdjust="spacing">${name}</text>`;
}
function pilotMarkup(view, p) {
  const x = view.width - 30;
  return `<circle cx="${x}" cy="21" r="12" fill="url(#${p}-halo)"/><circle cx="${x}" cy="21" r="6" fill="url(#${p}-steel)"/><circle cx="${x}" cy="21" r="4.2" fill="${view.theme.lamp}"/><circle cx="${x - 1.2}" cy="19.8" r="1.2" fill="#fff" opacity=".8"/>`;
}
function zoneMarkup(section, index, view, p) {
  const t = view.theme;
  const { title, x, y, width, height } = section;
  const cx = x + width / 2;
  const text = title ? `<text class="afx-fp-section-title" x="${cx}" y="${y + 12}">${xml(title)}</text>` : '';
  if (t.zones === 'band') {
    const stripe = title ? KNOBS[knobColour({ section: title, label: '' }, t)][0] : t.accent;
    return `<rect x="${x}" y="${y}" width="${width}" height="${height}" rx="2" fill="${t.well}" stroke="${t.frame}"/><rect x="${x + 6}" y="${y + 15}" width="${width - 12}" height="2" fill="${stripe}"/>${text}`;
  }
  if (t.zones === 'plate') {
    const fill = t.zoneFill || (t.light ? 'rgba(255,255,255,.18)' : 'rgba(255,255,255,.06)');
    const screws = [[x + 6, y + 6], [x + width - 6, y + 6], [x + 6, y + height - 6], [x + width - 6, y + height - 6]]
      .map(([sx, sy], corner) => screwMarkup(sx, sy, 2.2, (t.id * 23 + index * 41 + corner * 61) % 180, p)).join('');
    return `<rect x="${x}" y="${y}" width="${width}" height="${height}" rx="2" fill="${fill}" stroke="rgba(0,0,0,.45)"/><path d="M${x + 1} ${y + 1}H${x + width - 1}" stroke="rgba(255,255,255,.22)"/>${screws}${text}`;
  }
  const half = title.length * 3.6 + 6;
  const rules = title ? `<path d="M${x + 4} ${y + 9}H${cx - half}M${cx + half} ${y + 9}H${x + width - 4}" stroke="${t.dim}" stroke-width=".7"/>` : '';
  const groove = index ? `<path d="M${x - GAP / 2} ${y + 4}V${y + height - 4}" stroke="rgba(0,0,0,.5)"/><path d="M${x - GAP / 2 + 1} ${y + 4}V${y + height - 4}" stroke="rgba(255,255,255,.14)"/>` : '';
  return `${groove}${rules}${text}`;
}
function panelMarkup(view) {
  const { width, height, theme: t } = view;
  const p = `afxfp-${t.id}`;
  const colours = view.controls.map(control => knobColour(control, t));
  const cloth = t.finish === 'grille';
  const woven = cloth || t.header === 'grille';
  const backing = cloth ? `background:${t.panel}` : `background:${t.panel} url('${plateTile(t)}') 0 0/${TILE}px`;
  const weave = woven ? `<pattern id="${p}-g" width="5" height="5" patternUnits="userSpaceOnUse"><rect width="5" height="5" fill="#3a2f22"/><path d="M0 1.2H5M0 3.7H5" stroke="#6a5a43"/><path d="M1.2 0V5M3.7 0V5" stroke="#55482f"/></pattern>` : '';
  const cover = cloth ? `<rect width="${width}" height="${height}" fill="url(#${p}-g)"/>` : '';
  const header = t.header === 'grille' ? `<rect x="6" y="6" width="${width - 12}" height="${HEADER_H - 12}" rx="2" fill="url(#${p}-g)" stroke="#0a0a0b"/><rect x="6" y="${HEADER_H - 4}" width="${width - 12}" height="${height - HEADER_H - 6}" rx="2" fill="#171412" stroke="rgba(255,255,255,.1)"/>` : '';
  const zones = view.sections.map((section, index) => zoneMarkup(section, index, view, p)).join('');
  return `<svg class="afx-fp-panel" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" aria-hidden="true" style="${backing}"><defs>${gradients(p, colours, t.lamp)}${weave}</defs>${cover}<rect width="${width}" height="${height}" fill="url(#${p}-p)"/>${header}<path d="M0 .5H${width}" stroke="rgba(255,255,255,.22)"/><path d="M0 ${height - .5}H${width}" stroke="rgba(0,0,0,.6)"/>${plateScrews(view, p)}${nameMarkup(view, p)}${pilotMarkup(view, p)}${zones}</svg>`;
}
function polar(degrees, radius) {
  const angle = degrees * Math.PI / 180;
  return [38 + radius * Math.sin(angle), 44 - radius * Math.cos(angle)].map(point => point.toFixed(2));
}
function tickMarks(count) {
  let marks = '';
  for (let index = 0; index < count; index += 1) {
    const degrees = count > 1 ? -135 + 270 * index / (count - 1) : 0;
    marks += `M${polar(degrees, 21)}L${polar(degrees, 24.5)}`;
  }
  return marks;
}
function scaleMarkup(control, t) {
  const stepped = control.widget === 'stepped';
  let marks = tickMarks(stepped ? control.ticks : 11);
  let print = '';
  const number = (degrees, text) => {
    const [x, y] = polar(degrees, 28.5);
    return `<text class="afx-fp-num" x="${x}" y="${y}">${text}</text>`;
  };
  if (control.origin != null) {
    const ratio = Number.isFinite(control.min) ? toRatio(control, control.origin) : .5;
    const degrees = 270 * ratio - 135;
    marks += `M${polar(degrees, 21)}L${polar(degrees, 27)}`;
    print = number(-135, '−') + number(135, '+');
  } else if (t.numerals && !stepped) {
    print = [0, 2, 4, 6, 8, 10].map(mark => number(-135 + 27 * mark, mark)).join('');
  }
  return `<path class="afx-fp-ticks" d="${marks}"/>${print}`;
}
// Only the first .afx-fp-pointer turns, so every moving part of a knob sits in one group.
function knobArt(style, p, colour, pointer, turn = '') {
  const fill = `url(#${p}-${colour})`;
  const black = `url(#${p}-black)`;
  const steel = `url(#${p}-steel)`;
  const body = (r, paint) => `<circle cx="38" cy="44" r="${r}" fill="${paint}" stroke="#08080a" stroke-width=".7"/>`;
  const gloss = r => `<circle cx="38" cy="44" r="${r}" fill="url(#${p}-gloss)"/>`;
  const ribs = r => `<circle cx="38" cy="44" r="${r}" fill="none" stroke="#0a0a0b" stroke-opacity=".7" stroke-width="3" stroke-dasharray="1.4 1.4"/>`;
  const index = (from, to, stroke = pointer) => `<path d="M38 ${from}V${to}" stroke="${stroke}" stroke-width="2.2" stroke-linecap="round"/>`;
  const turns = parts => `<g class="afx-fp-pointer"${turn}>${parts}</g>`;
  const builds = {
    pointer: () => `${body(15, black)}${turns(`<path d="M38 24L44 36Q46 44 44 52Q42 59 38 59Q34 59 32 52Q30 44 32 36Z" fill="${fill}" stroke="#050506" stroke-width=".8"/>${index(26, 36)}`)}${gloss(12)}`,
    skirt: () => `${body(19, steel)}${turns(`${index(26, 31, '#141416')}${ribs(14.5)}`)}${body(13, black)}${gloss(13)}`,
    taper: () => `${body(18, fill)}${body(12.5, fill)}${turns(`${ribs(15.5)}${index(27, 40)}`)}${gloss(12.5)}`,
    cap: () => `${body(15, black)}${ribs(14.5)}${body(10, fill)}${turns(index(30, 44, '#f7f5ef'))}${gloss(10)}`,
    fluted: () => `${body(18, fill)}${body(13.5, fill)}${turns(`${ribs(16)}${index(29, 38)}`)}${gloss(13.5)}`,
    machined: () => `${body(18, black)}${body(14, colour === 'gold' ? fill : steel)}${turns(`${ribs(16.2)}${index(30, 40, '#0b0b0c')}`)}${gloss(14)}`
  };
  return `<circle cx="39" cy="46.5" r="21" fill="url(#${p}-shadow)"/>${builds[style]()}`;
}
function switchArt(style, p) {
  if (style === 'bat') {
    const nut = Array.from({ length: 6 }, (_, index) => polar(30 + 60 * index, 9.5)).join(' ');
    return `<circle cx="39" cy="46" r="13" fill="url(#${p}-shadow)"/><polygon points="${nut}" fill="url(#${p}-steel)" stroke="#2a2b2d" stroke-width=".6"/><circle cx="38" cy="44" r="5.4" fill="#131315"/><g class="afx-fp-lever"><path d="M35.6 44L34.4 28.5Q34.4 24.5 38 24.5Q41.6 24.5 41.6 28.5L40.4 44Z" fill="url(#${p}-chrome)" stroke="#2a2b2d" stroke-width=".5"/></g><circle class="afx-fp-halo" cx="61" cy="44" r="9" fill="url(#${p}-halo)"/><circle cx="61" cy="44" r="4.6" fill="url(#${p}-steel)"/><circle class="afx-fp-jewel" cx="61" cy="44" r="3.1"/><circle cx="60" cy="43" r="1" fill="#fff" opacity=".7"/>`;
  }
  return `<rect x="22" y="32" width="32" height="24" rx="2" fill="#0e0e10"/><g class="afx-fp-cap"><rect x="24" y="34" width="28" height="20" rx="1" fill="#2b2c30"/><rect class="afx-fp-lit" x="24" y="34" width="28" height="20" rx="1"/><rect x="24" y="34" width="28" height="7" rx="1" fill="#fff" opacity=".12"/></g>`;
}
function controlMarkup(control, t) {
  const p = `afxfp-${t.id}`;
  const fit = control.label.length > t.squeeze ? ' textLength="70" lengthAdjust="spacingAndGlyphs"' : '';
  const label = `<text class="afx-fp-label" x="38" y="11"${fit}>${xml(control.label)}</text>`;
  const value = '<text class="afx-fp-value" x="38" y="82"></text>';
  const colour = knobColour(control, t);
  const body = control.type === 'switch'
    ? switchArt(t.toggle, p)
    : `${scaleMarkup(control, t)}${knobArt(t.knob, p, colour, KNOBS[colour][2])}`;
  return `<svg width="${CELL_W}" height="${CELL_H}" viewBox="0 0 ${CELL_W} ${CELL_H}" aria-hidden="true">${label}${body}${value}</svg>`;
}
function paint(node, control, value, text) {
  const parts = node.afxFaceplateParts ||= {
    pointer: node.querySelector('.afx-fp-pointer'),
    value: node.querySelector('.afx-fp-value')
  };
  if (parts.value && parts.value.textContent !== text) parts.value.textContent = text;
  if (control.type === 'switch') {
    node.classList.toggle('on', Boolean(Number(value)));
    return;
  }
  const ratio = toRatio(control, control.widget === 'stepped' ? Math.round(Number(value)) : value);
  parts.pointer?.setAttribute('transform', `rotate(${(270 * ratio - 135).toFixed(2)} 38 44)`);
}

function needleScale(width, height, tape) {
  const cx = width / 2;
  const cy = height + NEEDLE_DROP;
  const radius = Math.min(height + 8, 126);
  const at = (degrees, r) => {
    const angle = degrees * Math.PI / 180;
    return `${(cx + r * Math.sin(angle)).toFixed(1)} ${(cy - r * Math.cos(angle)).toFixed(1)}`;
  };
  const arc = (from, to, r) => `M${at(from, r)}A${r} ${r} 0 0 1 ${at(to, r)}`;
  let ticks = '';
  for (let index = 0; index <= 16; index += 1) {
    const degrees = NEEDLE_SWEEP * (index / 8 - 1);
    ticks += `M${at(degrees, radius)}L${at(degrees, radius - (index % 4 ? 5 : 10))}`;
  }
  const red = tape ? `<path d="${arc(NEEDLE_SWEEP * .5, NEEDLE_SWEEP, radius - 1.5)}" fill="none" stroke="#b3261e" stroke-width="3"/>` : '';
  const [zeroX, zeroY] = at(NEEDLE_SWEEP, radius - 17).split(' ');
  const caption = tape
    ? `<text class="afx-fp-vu-text" x="${cx}" y="${height * .56}">VU</text>`
    : `<text class="afx-fp-vu-text small" x="${zeroX}" y="${zeroY}">0</text>`;
  return `<svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" aria-hidden="true"><path class="afx-fp-vu-tick" d="${arc(-NEEDLE_SWEEP, NEEDLE_SWEEP, radius)}${ticks}"/>${red}${caption}</svg>`;
}
function reelMarkup(width, height) {
  const cx = 54;
  const r = Math.min(42, height * .21);
  const top = height * .23;
  const bottom = height * .67;
  const mid = (top + bottom) / 2;
  const reel = y => {
    const spokes = [0, 120, 240].map(angle => `<path d="M${cx} ${y}V${y - r * .84}" stroke="#c4c6c8" stroke-width="${r * .28}" transform="rotate(${angle} ${cx} ${y})"/>`).join('');
    return `<circle cx="${cx}" cy="${y}" r="${r}" fill="url(#afxfp-flange)"/><circle cx="${cx}" cy="${y}" r="${r * .7}" fill="#15110e"/><g class="afx-fp-reel"><circle cx="${cx}" cy="${y}" r="${r - 1}" fill="none" stroke="#c4c6c8" stroke-width="2"/>${spokes}<circle cx="${cx}" cy="${y}" r="${r * .3}" fill="#dfe0e1"/><circle cx="${cx}" cy="${y}" r="${r * .09}" fill="#17181a"/></g>`;
  };
  const tape = `M${cx + r * .7} ${top - r * .3}L108 ${mid - 18}L108 ${mid + 18}L${cx + r * .7} ${bottom + r * .3}`;
  const rollers = [mid - 18, mid + 18].map(y => `<circle cx="108" cy="${y}" r="4" fill="#c9cbcc" stroke="#2a2a2c"/>`).join('');
  return `<svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" aria-hidden="true"><defs><radialGradient id="afxfp-flange"><stop offset=".7" stop-color="#3a3532"/><stop offset="1" stop-color="#1c1815"/></radialGradient></defs>${reel(top)}${reel(bottom)}<path d="${tape}" fill="none" stroke="#3a2a1c" stroke-width="1.4"/><rect x="101" y="${mid - 9}" width="17" height="18" rx="2" fill="#26272a" stroke="#6d7073"/>${rollers}</svg>`;
}
function meterMarkup(meter) {
  const box = `style="left:${meter.x}px;top:${meter.y}px;width:${meter.width}px;height:${meter.height}px"`;
  const data = `data-kind="${meter.kind}" data-source="${meter.source}"`;
  const title = `<span class="afx-fp-meter-title">${xml(meter.title)}</span>`;
  if (meter.kind === 'needle') {
    const length = Math.min(meter.height + 8, 126) + 4;
    const rest = meter.sweep === 'up' ? -NEEDLE_SWEEP : NEEDLE_SWEEP;
    return `<div class="afx-fp-meter needle idle" ${data} data-sweep="${meter.sweep}" ${box}>${needleScale(meter.width, meter.height, meter.tape)}<i class="afx-fp-needle" style="height:${length}px;bottom:-${NEEDLE_DROP}px;transform:rotate(${rest}deg)"></i><span class="afx-fp-hood">${meter.tape ? '' : xml(meter.title)}</span><span class="afx-fp-glass"></span></div>`;
  }
  if (meter.kind === 'ladder') {
    return `<div class="afx-fp-meter ladder idle" ${data} data-flip="${meter.flip ? 1 : 0}" ${box}>${title}<span class="afx-fp-leds">${'<i></i>'.repeat(meter.leds)}</span></div>`;
  }
  if (meter.kind === 'clip') {
    return `<div class="afx-fp-meter lamp idle" ${data} ${box}>${title}<b class="afx-fp-clip"></b></div>`;
  }
  if (meter.kind === 'reels') {
    return `<div class="afx-fp-meter reels idle" ${data} ${box}>${reelMarkup(meter.width, meter.height)}${title}</div>`;
  }
  return `<div class="afx-fp-meter bar idle" ${data} data-fill="${meter.fill}" ${box}>${title}<span class="afx-fp-bar"><i class="afx-fp-fill"></i></span>${meter.source === 'peakmeter' ? '<b class="afx-fp-clip"></b>' : ''}</div>`;
}
  function paintMeter(element, reading) {
    const meter = reading?.meters?.[element.dataset.source];
    const kind = element.dataset.kind;
    const resting = !meter || Boolean(reading.bypassed);
    element.classList.toggle('idle', !meter);
    if (kind === 'reels') {
      element.classList.toggle('running', !resting);
      return;
    }
    const clip = element.querySelector('.afx-fp-clip');
    if (clip) clip.classList.toggle('on', !resting && Boolean(reading.clipped));
    if (kind === 'clip') return;
    const level = resting ? 0 : clamp(Number(meter.level) || 0, 0, 1);
    if (kind === 'ladder') {
      const lamps = element.querySelectorAll('.afx-fp-leds i');
      const flip = element.dataset.flip === '1';
      const leds = !resting && meter.leds;
      lamps.forEach((lamp, index) => {
        const lit = leds ? leds[flip ? lamps.length - 1 - index : index] : index < Math.round(level * lamps.length);
        lamp.classList.toggle('on', Boolean(lit));
      });
      return;
    }
    if (kind === 'needle') {
      const down = element.dataset.sweep === 'down';
      const angle = down ? NEEDLE_SWEEP * (1 - 2 * level) : NEEDLE_SWEEP * (2 * level - 1);
      element.querySelector('.afx-fp-needle').style.transform = `rotate(${angle.toFixed(2)}deg)`;
      return;
    }
    element.querySelector('.afx-fp-fill').style.transform = `scaleY(${level.toFixed(3)})`;
  }

const thumbnails = new Map();
function thumbnail(typeId) {
  const id = Number(typeId);
  if (thumbnails.has(id)) return thumbnails.get(id);
  const effect = window.AFX_PROTOCOL_MAP?.effects?.find(item => item.type_id === id);
  if (!effect) return '';
  const t = theme(id);
  const colours = t.roles === 'strip' ? [t.colour, 'blue', 'green', 'red', 'white']
    : t.roles === 'console' ? ['red', 'blue', 'red', 'blue', 'grey']
    : Array(5).fill(t.colour);
  const gauge = (METERS[id] || []).some(meter => meter.kind === 'needle');
  const knobs = colours.slice(0, gauge ? 3 : 5).map((colour, index) => {
    const turn = ` transform="rotate(${-60 + index * 30} 38 44)"`;
    return `<g transform="translate(${386 - index * 50 - 30.4} ${62 - 35.2}) scale(.8)">${knobArt(t.knob, 'k', colour, KNOBS[colour][2], turn)}</g>`;
  }).join('');
  const screws = [[14, 12], [406, 12], [14, 88], [406, 88]]
    .map(([x, y], index) => screwMarkup(x, y, 4, (id * 37 + index * 61) % 180, 'k')).join('');
  const [dial, printing] = VU_FACES[t.vu];
  const vu = gauge ? `<rect x="176" y="14" width="82" height="72" rx="3" fill="${dial}" stroke="#0c0c0d" stroke-width="3"/><path d="M186 52A42 42 0 0 1 248 52" fill="none" stroke="${printing}" stroke-width="1.2"/><path d="M217 88L196 40" stroke="#111" stroke-width="1.4"/><rect x="178" y="68" width="78" height="17" fill="#17171a"/>` : '';
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 420 100" preserveAspectRatio="xMidYMid slice"><defs>${gradients('k', colours, t.lamp)}</defs><rect width="420" height="100" fill="${t.panel}"/><rect width="420" height="100" fill="url(#k-p)"/><path d="M0 .5H420" stroke="#fff" stroke-opacity=".2"/><path d="M0 99.5H420" stroke="#000" stroke-opacity=".6"/>${screws}<text x="26" y="33" font-family="${t.font}" font-size="19" font-weight="700" letter-spacing="1" fill="${t.ink}">${xml(effect.display_name)}</text>${vu}${knobs}</svg>`;
  const uri = dataUri(svg);
  thumbnails.set(id, uri);
  return uri;
}

  const css = document.createElement('style');
css.textContent = `
.afx-fp-panel{position:absolute;left:0;top:0;display:block;pointer-events:none;user-select:none;will-change:transform}
.afx-fp-name{font-family:var(--fp-font);font-size:15px;font-weight:700;letter-spacing:.09em;fill:var(--fp-ink)}
.afx-fp-name.plated{font-size:14px;letter-spacing:0;fill:#191816}
.afx-fp-section-title{font-family:var(--fp-font);font-size:9px;font-weight:600;letter-spacing:.16em;fill:var(--fp-ink);text-anchor:middle}
.afx-native-control svg{position:absolute;left:0;top:0;display:block;pointer-events:none}
.afx-native-control:disabled{opacity:.5;cursor:default}
.afx-fp-label{font-family:var(--fp-font);font-size:9.5px;font-weight:600;letter-spacing:.05em;fill:var(--fp-ink);text-anchor:middle}
.afx-fp-value{font-family:var(--fp-font);font-size:8.5px;letter-spacing:.03em;fill:var(--fp-dim);text-anchor:middle}
.afx-fp-num{font-family:var(--fp-font);font-size:6.5px;fill:var(--fp-dim);text-anchor:middle;dominant-baseline:central}
.afx-fp-ticks{fill:none;stroke:var(--fp-dim);stroke-width:.9}
.afx-fp-lever{transform:scaleY(-1);transform-origin:38px 44px;transition:transform .06s}
.afx-native-control.on .afx-fp-lever{transform:none}
.afx-fp-halo{opacity:0;transition:opacity .08s}
.afx-native-control.on .afx-fp-halo{opacity:1}
.afx-fp-jewel{fill:#2a1a14}
.afx-native-control.on .afx-fp-jewel{fill:var(--fp-lamp)}
.afx-fp-lit{fill:var(--fp-lamp);opacity:0;transition:opacity .08s}
.afx-native-control.on .afx-fp-lit{opacity:.92}
.afx-native-control.on .afx-fp-cap{transform:translateY(1px)}
.afx-fp-meters{position:absolute;inset:0;pointer-events:none;will-change:transform}
.afx-fp-meter{position:absolute;box-sizing:border-box;overflow:hidden;border-radius:3px;font-family:var(--fp-font);transition:opacity .2s}
.afx-fp-meter.idle{opacity:.55}
.afx-fp-meter-title{position:absolute;left:0;right:0;top:4px;text-align:center;color:var(--fp-dim);font-size:8px;font-weight:600;letter-spacing:.1em}
.afx-fp-meter.needle,.afx-fp-meter.needle.idle{opacity:1}
.afx-fp-meter.needle{background:radial-gradient(120% 100% at 50% 110%,var(--fp-vu-glow),transparent 62%),linear-gradient(var(--fp-vu),var(--fp-vu))}
.afx-fp-meter.needle svg{position:absolute;left:0;top:0}
.afx-fp-vu-tick{fill:none;stroke:var(--fp-vu-ink);stroke-width:1}
.afx-fp-vu-text{font-family:var(--fp-font);font-size:15px;font-weight:700;fill:var(--fp-vu-ink);text-anchor:middle}
.afx-fp-vu-text.small{font-size:9px}
.afx-fp-needle{position:absolute;left:50%;width:1.6px;margin-left:-.8px;background:linear-gradient(90deg,#2c2c2e,#060607);transform-origin:50% 100%;transition:transform .07s ease-out}
.afx-fp-hood{position:absolute;left:0;right:0;bottom:0;height:24px;display:grid;place-items:center;padding-top:5px;box-sizing:border-box;background:linear-gradient(#2c2c2f,#0f0f11);color:#d8d4c6;font-size:7.5px;font-weight:600;letter-spacing:.14em;border-radius:50% 50% 0 0/100% 100% 0 0}
.afx-fp-glass{position:absolute;inset:0;pointer-events:none;border-radius:3px;box-shadow:inset 0 0 0 3px #0c0c0d,inset 0 0 0 4px rgba(255,255,255,.14),inset 0 5px 10px rgba(0,0,0,.45);background:linear-gradient(115deg,rgba(255,255,255,.2) 0,rgba(255,255,255,.04) 30%,transparent 31%);transition:background-color .2s}
.afx-fp-meter.needle.idle .afx-fp-glass{background-color:rgba(0,0,0,.38)}
.afx-fp-meter.bar[data-source="peakmeter"] .afx-fp-meter-title{left:4px;text-align:left}
.afx-fp-meter.bar::before{content:"";position:absolute;left:6px;width:5px;top:18px;bottom:8px;background:repeating-linear-gradient(180deg,var(--fp-dim) 0 1px,transparent 1px 12.5%)}
.afx-fp-bar{position:absolute;left:14px;right:14px;top:18px;bottom:8px;background:#0c0d0e;border-radius:1px;overflow:hidden;box-shadow:0 0 0 1px #000,0 1px 0 1px rgba(255,255,255,.12)}
.afx-fp-bar::after{content:"";position:absolute;inset:0;background:repeating-linear-gradient(0deg,transparent 0 4px,#0c0d0e 4px 6px);pointer-events:none}
.afx-fp-fill{position:absolute;inset:0;transform:scaleY(0);transition:transform .05s linear}
[data-fill="up"] .afx-fp-fill{transform-origin:50% 100%;background:linear-gradient(90deg,#3f8f55,#86d690,#3f8f55)}
[data-fill="down"] .afx-fp-fill{transform-origin:50% 0;background:linear-gradient(90deg,#b5721f,#f0b65a,#b5721f)}
.afx-fp-clip{position:absolute;right:4px;top:4px;width:8px;height:8px;border-radius:50%;background:radial-gradient(circle at 35% 30%,#7a2a24,#2a0a08);box-shadow:0 0 0 1px #0a0a0b;pointer-events:auto;cursor:pointer}
.afx-fp-clip.on{background:radial-gradient(circle at 35% 30%,#ffb3a6,#ff3b30 55%,#a81810);box-shadow:0 0 0 1px #0a0a0b,0 0 6px #ff3b30}
.afx-fp-meter.lamp .afx-fp-clip{right:auto;left:50%;top:50%;width:14px;height:14px;margin:-7px 0 0 -7px}
.afx-fp-leds{position:absolute;left:12px;right:12px;top:18px;bottom:8px;padding:2px;box-sizing:border-box;display:flex;flex-direction:column;gap:2px;background:#0c0d0e;box-shadow:0 0 0 1px #000,0 1px 0 1px rgba(255,255,255,.12)}
.afx-fp-leds i{flex:1 1 0;min-height:2px;background:#2a1411}
.afx-fp-leds i.on{background:linear-gradient(#ff7a55,#e23a22);box-shadow:0 0 4px rgba(255,90,50,.65)}
.afx-fp-meter.reels{background:transparent}
.afx-fp-meter.reels svg{display:block}
.afx-fp-meter.reels .afx-fp-meter-title{top:auto;bottom:4px}
.afx-fp-reel{transform-box:fill-box;transform-origin:center;animation:afxfp-spin 3.2s linear infinite;animation-play-state:paused}
.afx-fp-meter.reels.running .afx-fp-reel{animation-play-state:running}
@keyframes afxfp-spin{to{transform:rotate(360deg)}}
@media (prefers-reduced-motion:reduce){.afx-fp-reel{animation:none}.afx-fp-needle,.afx-fp-fill{transition:none}}
`;
  document.head.appendChild(css);

  window.AfxFaceplates = { layout, theme, themeVars, panelMarkup, controlMarkup, meterMarkup, paint, paintMeter, toRatio, fromRatio, thumbnail };
})();
