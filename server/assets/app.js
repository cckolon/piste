(() => {
  'use strict';
  const $ = (s, el = document) => el.querySelector(s);
  const $$ = (s, el = document) => [...el.querySelectorAll(s)];
  const css = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

  // ---------------------------------------------------------------- formatting

  function fmtTimes(root = document) {
    for (const el of $$('time[data-t]', root)) {
      const d = new Date(+el.dataset.t * 1000);
      el.textContent = d.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
      el.title = d.toString();
    }
  }

  const sig = (v, n) => String(+v.toPrecision(n));
  function fmtNum(v, n = 4) {
    if (v == null || !isFinite(v)) return '–';
    const a = Math.abs(v);
    if (a === 0) return '0';
    if (a >= 1e9 || a < 1e-4) return v.toExponential(2);
    if (a >= 1e6) return sig(v / 1e6, n) + 'M';
    if (a >= 1e4) return sig(v / 1e3, n) + 'k';
    return sig(v, n);
  }
  function fmtDur(s) {
    if (s == null || !isFinite(s)) return '';
    const neg = s < 0 ? '-' : '';
    s = Math.abs(s);
    if (s < 60) return neg + sig(s, 3) + 's';
    const m = Math.floor(s / 60), sec = Math.round(s % 60);
    if (s < 3600) return neg + m + 'm' + (sec ? ' ' + sec + 's' : '');
    const h = Math.floor(s / 3600), min = Math.round((s % 3600) / 60);
    if (s < 86400) return neg + h + 'h' + (min ? ' ' + min + 'm' : '');
    const d = Math.floor(s / 86400), hr = Math.round((s % 86400) / 3600);
    return neg + d + 'd' + (hr ? ' ' + hr + 'h' : '');
  }

  fmtTimes();
  document.addEventListener('htmx:afterSwap', (e) => fmtTimes(e.target));

  const ws = $('#ws');
  if (!ws) return;

  // ---------------------------------------------------------------- state

  const project = ws.dataset.project;
  const fixed = ws.dataset.fixed ? +ws.dataset.fixed : null;
  const panel = $('#panel');
  const runsEl = $('#runs');
  const runq = $('#runq');

  const LS = 'piste:' + project + ':';
  const store = {
    get(k, d) {
      try {
        const v = localStorage.getItem(LS + k);
        return v == null ? d : JSON.parse(v);
      } catch {
        return d;
      }
    },
    set(k, v) {
      try {
        localStorage.setItem(LS + k, JSON.stringify(v));
      } catch {}
    },
  };

  /** Settings shared by every chart. */
  const S = {
    tab: store.get('tab', 'charts'),
    x: store.get('x', 'step'),
    smooth: store.get('smooth', 0),
    log: store.get('log', false),
  };
  /** id -> {id, name, state, color}, read from the server-rendered run list. */
  const runs = new Map();
  const stored = fixed == null ? store.get('sel', null) : [fixed];
  /** Selected run ids; null until the run list gives us a default. */
  let sel = stored ? new Set(stored) : null;

  const selIds = () => [...(sel || [])].filter((id) => runs.has(id)).sort((a, b) => a - b);

  function readRuns() {
    runs.clear();
    for (const el of $$('.run', runsEl)) {
      const id = +el.dataset.id;
      runs.set(id, { id, name: el.dataset.name, state: el.dataset.state, color: +el.dataset.color });
    }
    if (sel === null && runs.size) {
      // The list is newest first: start with the eight most recent runs.
      sel = new Set([...runs.keys()].slice(0, 8));
      store.set('sel', [...sel]);
    }
    applyRunUI();
  }

  function applyRunUI() {
    const q = runq ? runq.value.trim().toLowerCase() : '';
    for (const el of $$('.run', runsEl)) {
      const on = !!sel && sel.has(+el.dataset.id);
      $('input', el).checked = on;
      el.classList.toggle('off', !on);
      el.hidden = !!q && !el.dataset.name.toLowerCase().includes(q);
    }
  }

  function setSel(next) {
    sel = next;
    store.set('sel', [...sel]);
    applyRunUI();
    loadPanel(true);
  }

  // ---------------------------------------------------------------- tooltip

  const tip = document.createElement('div');
  tip.id = 'tip';
  tip.hidden = true;
  document.body.append(tip);
  let tipOwner = null;

  // ---------------------------------------------------------------- charts

  const DASH = [undefined, [6, 4], [2, 3]];
  const charts = new Map(); // .chart element -> Chart
  let theme = 0;

  function ema(y, a) {
    const out = new Array(y.length);
    let acc = 0, n = 0;
    for (let i = 0; i < y.length; i++) {
      const v = y[i];
      if (v == null) {
        out[i] = v;
        continue;
      }
      acc = acc * a + (1 - a) * v;
      n++;
      out[i] = acc / (1 - Math.pow(a, n)); // debiased, so the start is not dragged to zero
    }
    return out;
  }

  class Chart {
    constructor(el) {
      this.el = el;
      this.metric = el.dataset.metric;
      this.plotEl = $('.plot', el);
      this.range = null; // [lo, hi] while zoomed
      this.u = null;
      this.key = '';
      this.seq = 0;
      this.visible = false;
      this.stale = true;
      this.dead = false;
    }

    /** System stats have no training step, so they are always shown over time. */
    xmode() {
      return this.metric.startsWith('system/') ? 'time' : S.x;
    }

    async load(user) {
      this.stale = false;
      const ids = selIds();
      if (!ids.length) return this.draw([], this.xmode());
      const x = this.xmode();
      const p = new URLSearchParams({
        metric: this.metric,
        runs: ids.join(','),
        x,
        w: String(Math.max(200, this.plotEl.clientWidth || 600)),
      });
      if (S.smooth > 0) p.set('mean', '1');
      if (this.range) {
        p.set('lo', this.range[0]);
        p.set('hi', this.range[1]);
      }
      const seq = ++this.seq;
      // A user-triggered reload keeps the old frame, dimmed, until data arrives.
      if (user) this.el.classList.add('loading');
      let res;
      try {
        res = await (await fetch('/api/series?' + p)).json();
      } catch {
        if (seq === this.seq) this.el.classList.remove('loading');
        return;
      }
      if (seq !== this.seq || this.dead) return;
      this.el.classList.remove('loading');
      this.draw(res.runs.filter((r) => r.x.length && runs.has(r.id)), x);
    }

    note(text) {
      let n = $('.note', this.plotEl);
      if (!text) return n && n.remove();
      if (!n) {
        n = document.createElement('div');
        n.className = 'note';
        this.plotEl.append(n);
      }
      n.textContent = text;
    }

    resize(box) {
      if (this.u) this.u.setSize({ width: box.width, height: box.height });
    }

    destroy() {
      if (this.u) this.u.destroy();
      this.u = null;
      this.key = '';
      if (tipOwner === this) tip.hidden = true;
    }

    draw(rs, x) {
      if (!rs.length) {
        this.destroy();
        this.note(this.range ? 'No data in this range. Double-click to reset.' : 'No data');
        return;
      }
      this.note(null);
      const tables = rs.map((r) => {
        let y = r.y;
        if (S.smooth > 0) y = ema(y, S.smooth);
        if (S.log) y = y.map((v) => (v > 0 ? v : null));
        return [r.x, y];
      });
      const data = tables.length === 1 ? tables[0] : uPlot.join(tables);
      const key = [rs.map((r) => r.id).join(','), x, S.log, theme].join('|');
      if (this.u && key === this.key) {
        this.u.setData(data);
        return;
      }
      this.destroy();
      this.key = key;
      this.x = x;
      this.rs = rs.map((r) => runs.get(r.id));
      this.u = new uPlot(this.opts(x), data, this.plotEl);
      this.u.over.addEventListener('dblclick', () => {
        if (!this.range) return;
        this.range = null;
        this.load(true);
      });
    }

    opts(x) {
      const ink2 = css('--ink-2'), grid = css('--grid'), axis = css('--axis');
      const font = '11px system-ui, -apple-system, "Segoe UI", sans-serif';
      return {
        width: this.plotEl.clientWidth || 600,
        height: this.plotEl.clientHeight || 230,
        legend: { show: false }, // the run list is the legend
        cursor: {
          drag: { x: true, y: false, setScale: false },
          sync: { key: 'piste-' + x, filters: { pub: (type) => type === 'mousemove' || type === 'mouseleave' } },
          points: { size: 8 },
          // A run with no point near the cursor shows no marker and no tooltip row.
          hover: { prox: 30 },
        },
        scales: { x: { time: false }, y: { distr: S.log ? 3 : 1 } },
        series: [
          {},
          ...this.rs.map((r) => ({
            label: r.name,
            stroke: css('--s' + (r.color % 8)),
            width: 2,
            dash: DASH[Math.floor(r.color / 8) % 3],
            spanGaps: true,
            points: { size: 8 },
          })),
        ],
        axes: [
          {
            stroke: ink2,
            font,
            size: 30,
            grid: { stroke: grid, width: 1 },
            ticks: { stroke: axis, width: 1, size: 4 },
            values: (u, vals) => vals.map((v) => (x === 'time' ? fmtDur(v) : fmtNum(v))),
          },
          {
            stroke: ink2,
            font,
            size: 56,
            grid: { stroke: grid, width: 1 },
            ticks: { show: false },
            values: (u, vals) => vals.map((v) => fmtNum(v)),
          },
        ],
        hooks: {
          setSelect: [(u) => this.onSelect(u)],
          setCursor: [(u) => this.onCursor(u)],
        },
      };
    }

    /** Drag-zoom: refetch the selected range at full resolution. */
    onSelect(u) {
      if (this.clearing || u.select.width < 4) return;
      const lo = u.posToVal(u.select.left, 'x');
      const hi = u.posToVal(u.select.left + u.select.width, 'x');
      this.clearing = true;
      u.setSelect({ left: 0, top: 0, width: 0, height: 0 }, false);
      this.clearing = false;
      this.range = [lo, hi];
      this.load(true);
    }

    onCursor(u) {
      const { left, top, idx } = u.cursor;
      if (idx == null || left < 0 || !u.over.matches(':hover')) {
        if (tipOwner === this) tip.hidden = true;
        return;
      }
      const xv = u.posToVal(left, 'x');
      const head = document.createElement('div');
      head.className = 'tip-x';
      head.textContent = this.x === 'time' ? fmtDur(xv) : 'step ' + Math.round(xv).toLocaleString();
      const rows = [head];
      this.rs.forEach((r, i) => {
        const j = u.cursor.idxs[i + 1];
        if (j == null || u.data[i + 1][j] == null) return;
        const row = document.createElement('div');
        row.className = 'tip-row';
        const key = document.createElement('span');
        key.className = `sw c${r.color % 8} d${Math.floor(r.color / 8) % 3}`;
        const val = document.createElement('span');
        val.className = 'tip-val';
        val.textContent = fmtNum(u.data[i + 1][j], 5);
        const name = document.createElement('span');
        name.className = 'tip-name';
        name.textContent = r.name;
        row.append(key, val, name);
        rows.push(row);
      });
      if (rows.length === 1) {
        tip.hidden = true;
        return;
      }
      tip.replaceChildren(...rows);
      tip.hidden = false;
      tipOwner = this;
      const box = u.over.getBoundingClientRect();
      let px = box.left + left + 16, py = box.top + top + 16;
      if (px + tip.offsetWidth > innerWidth - 8) px = box.left + left - tip.offsetWidth - 16;
      if (py + tip.offsetHeight > innerHeight - 8) py = innerHeight - tip.offsetHeight - 8;
      tip.style.left = Math.max(4, px) + 'px';
      tip.style.top = Math.max(4, py) + 'px';
    }
  }

  // ---------------------------------------------------------------- heatmaps

  const heatRun = {}; // metric -> run id picked by the user
  const HEAT_PAD = { left: 58, right: 52, top: 6, bottom: 24 };

  function hexRgb(hex) {
    const n = parseInt(hex.slice(1), 16);
    return [n >> 16, (n >> 8) & 255, n & 255];
  }

  function niceTicks(lo, hi, count) {
    const raw = (hi - lo) / count;
    const mag = Math.pow(10, Math.floor(Math.log10(raw)));
    const step = Math.max(1, [1, 2, 5, 10].find((m) => m * mag >= raw) * mag);
    const out = [];
    for (let v = Math.ceil(lo / step) * step; v <= hi; v += step) out.push(v);
    return out;
  }

  /** A keyed metric, which shows one run at a time. */
  class KeyedPanel {
    constructor(el) {
      this.el = el;
      this.metric = el.dataset.metric;
      this.candidates = el.dataset.runs.split(',').map(Number);
      this.plotEl = $('.plot', el);
      this.runEl = $('.chart-run', el);
      this.range = null;
      this.res = null;
      this.seq = 0;
      this.visible = false;
      this.stale = true;
      this.dead = false;
    }

    /** The run shown: the user's pick, else the newest selected run that logged the metric. */
    run() {
      const shown = this.candidates.filter((id) => sel && sel.has(id) && runs.has(id));
      const picked = heatRun[this.metric];
      return { shown, id: shown.includes(picked) ? picked : shown[shown.length - 1] };
    }

    title(shown, id) {
      this.runEl.replaceChildren();
      if (fixed != null || id == null) return;
      const r = runs.get(id);
      const key = document.createElement('span');
      key.className = `sw c${r.color % 8} d${Math.floor(r.color / 8) % 3}`;
      this.runEl.append(key);
      if (shown.length === 1) {
        this.runEl.append(r.name);
        return;
      }
      const pick = document.createElement('select');
      pick.setAttribute('aria-label', 'Run shown');
      for (const other of shown) pick.add(new Option(runs.get(other).name, other, false, other === id));
      pick.addEventListener('change', () => {
        heatRun[this.metric] = +pick.value;
        this.range = null;
        this.load(true);
      });
      this.runEl.append(pick);
    }

    async load(user) {
      this.stale = false;
      const { shown, id } = this.run();
      this.title(shown, id);
      if (id == null) return this.draw(null);
      const p = new URLSearchParams({
        run: id,
        metric: this.metric,
        w: String(Math.max(50, (this.plotEl.clientWidth || 600) - HEAT_PAD.left - HEAT_PAD.right)),
      });
      if (this.range) {
        p.set('lo', this.range[0]);
        p.set('hi', this.range[1]);
      }
      const seq = ++this.seq;
      if (user) this.el.classList.add('loading');
      let res;
      try {
        const r = await fetch('/api/keyed?' + p);
        res = r.ok ? await r.json() : null;
      } catch {
        if (seq === this.seq) this.el.classList.remove('loading');
        return;
      }
      if (seq !== this.seq || this.dead) return;
      this.el.classList.remove('loading');
      this.draw(res);
    }

    note(text) {
      Chart.prototype.note.call(this, text);
    }

    /** False, with a note in the plot, when there is nothing to draw. */
    has(res) {
      const any = !!res && res.steps.length > 0 && res.keys.length > 0;
      this.note(any ? null : this.range ? 'No data in this range. Double-click to reset.' : 'No data');
      return any;
    }
  }

  /** Steps across, keys up, colour for the value. */
  class Heat extends KeyedPanel {
    constructor(el) {
      super(el);
      this.canvas = document.createElement('canvas');
      this.cursor = document.createElement('div');
      this.cursor.className = 'heat-cursor';
      this.cursor.hidden = true;
      this.select = document.createElement('div');
      this.select.className = 'u-select heat-select';
      this.select.hidden = true;
      this.plotEl.append(this.canvas, this.cursor, this.select);
      this.canvas.addEventListener('mousemove', (e) => this.onMove(e));
      this.canvas.addEventListener('mouseleave', () => this.hideTip());
      this.canvas.addEventListener('mousedown', (e) => this.onDown(e));
      this.canvas.addEventListener('dblclick', () => {
        if (!this.range) return;
        this.range = null;
        this.load(true);
      });
    }

    hideTip() {
      this.cursor.hidden = true;
      if (tipOwner === this) tip.hidden = true;
    }

    destroy() {
      this.hideTip();
    }

    resize() {
      this.draw(this.res);
    }

    draw(res) {
      this.res = res;
      this.hideTip();
      const W = this.plotEl.clientWidth || 600, H = this.plotEl.clientHeight || 230;
      const dpr = devicePixelRatio || 1;
      this.canvas.width = W * dpr;
      this.canvas.height = H * dpr;
      const g = this.canvas.getContext('2d');
      g.setTransform(dpr, 0, 0, dpr, 0, 0);
      g.clearRect(0, 0, W, H);
      if (!this.has(res)) {
        this.geo = null;
        return;
      }

      const cols = res.steps.length, rows = res.keys.length;
      // A column lasts until the next one; the last is as wide as the one before it.
      const lastWidth = cols > 1 ? res.steps[cols - 1] - res.steps[cols - 2] : 1;
      const x0 = res.steps[0], x1 = res.steps[cols - 1] + lastWidth;
      const left = HEAT_PAD.left, top = HEAT_PAD.top;
      const pw = W - left - HEAT_PAD.right, ph = H - top - HEAT_PAD.bottom;
      const xpos = (step) => left + ((step - x0) / (x1 - x0)) * pw;
      const edges = [...res.steps.map(xpos), left + pw];
      let [lo, hi] = res.domain || [res.min ?? 0, res.max ?? 1];
      if (hi <= lo) [lo, hi] = [lo - 0.5, lo + 0.5];

      const stops = ['--heat-0', '--heat-1', '--heat-2'].map((name) => hexRgb(css(name)));
      const colour = (v) => {
        const f = Math.min(1, Math.max(0, (v - lo) / (hi - lo))) * (stops.length - 1);
        const i = Math.min(stops.length - 2, Math.floor(f));
        return stops[i].map((ch, j) => Math.round(ch + (stops[i + 1][j] - ch) * (f - i)));
      };

      const cells = new Float64Array(cols * rows).fill(NaN);
      const image = new ImageData(cols, rows);
      for (let i = 0; i < res.v.length; i++) {
        const c = res.c[i], k = res.k[i];
        cells[c * rows + k] = res.v[i];
        const [r, gr, b] = colour(res.v[i]);
        // the first key is the bottom row
        image.data.set([r, gr, b, 255], ((rows - 1 - k) * cols + c) * 4);
      }
      const off = document.createElement('canvas');
      off.width = cols;
      off.height = rows;
      off.getContext('2d').putImageData(image, 0, 0);
      g.imageSmoothingEnabled = false;
      for (let c = 0; c < cols; c++) g.drawImage(off, c, 0, 1, rows, edges[c], top, edges[c + 1] - edges[c], ph);
      this.geo = { cols, rows, edges, cells, left, top, pw, ph, x0, x1 };

      const ink2 = css('--ink-2'), axis = css('--axis');
      g.font = '11px system-ui, -apple-system, "Segoe UI", sans-serif';
      g.fillStyle = ink2;
      g.strokeStyle = axis;
      g.lineWidth = 1;
      g.textBaseline = 'top';
      g.textAlign = 'center';
      for (const t of niceTicks(x0, x1, Math.max(2, Math.floor(pw / 80)))) {
        const x = Math.round(xpos(t)) + 0.5;
        g.beginPath();
        g.moveTo(x, top + ph);
        g.lineTo(x, top + ph + 4);
        g.stroke();
        g.fillText(fmtNum(t), x, top + ph + 7);
      }
      g.textBaseline = 'middle';
      g.textAlign = 'right';
      const every = Math.ceil(rows / Math.max(1, Math.floor(ph / 18)));
      for (let k = 0; k < rows; k += every) {
        let label = res.numeric ? fmtNum(+res.keys[k]) : res.keys[k];
        while (label.length > 1 && g.measureText(label).width > left - 8) label = label.slice(0, -2) + '…';
        g.fillText(label, left - 6, top + ph - (k + 0.5) * (ph / rows));
      }

      const bar = g.createLinearGradient(0, top + ph, 0, top);
      stops.forEach((s, i) => bar.addColorStop(i / (stops.length - 1), `rgb(${s})`));
      g.fillStyle = bar;
      g.fillRect(left + pw + 8, top, 8, ph);
      g.fillStyle = ink2;
      g.textAlign = 'left';
      g.textBaseline = 'top';
      g.fillText(fmtNum(hi, 3), left + pw + 20, top);
      g.textBaseline = 'bottom';
      g.fillText(fmtNum(lo, 3), left + pw + 20, top + ph);
    }

    /** Column and row under a mouse event, or null outside the plot. */
    cell(e) {
      const geo = this.geo;
      if (!geo) return null;
      const box = this.canvas.getBoundingClientRect();
      const x = e.clientX - box.left, y = e.clientY - box.top;
      if (x < geo.left || x >= geo.left + geo.pw || y < geo.top || y >= geo.top + geo.ph) return null;
      let c = 0;
      while (c + 1 < geo.cols && geo.edges[c + 1] <= x) c++;
      const k = Math.min(geo.rows - 1, Math.floor(((geo.top + geo.ph - y) / geo.ph) * geo.rows));
      return { c, k, x, y };
    }

    onMove(e) {
      const at = this.cell(e), geo = this.geo;
      const v = at ? geo.cells[at.c * geo.rows + at.k] : NaN;
      if (!at || Number.isNaN(v)) return this.hideTip();
      const rowH = geo.ph / geo.rows;
      Object.assign(this.cursor.style, {
        left: geo.edges[at.c] + 'px',
        top: geo.top + geo.ph - (at.k + 1) * rowH + 'px',
        width: geo.edges[at.c + 1] - geo.edges[at.c] + 'px',
        height: rowH + 'px',
      });
      this.cursor.hidden = false;
      const head = document.createElement('div');
      head.className = 'tip-x';
      head.textContent = 'step ' + this.res.steps[at.c].toLocaleString();
      const row = document.createElement('div');
      row.className = 'tip-row';
      const val = document.createElement('span');
      val.className = 'tip-val';
      val.textContent = fmtNum(v, 5);
      const name = document.createElement('span');
      name.className = 'tip-name';
      name.textContent = this.res.keys[at.k];
      row.append(val, name);
      tip.replaceChildren(head, row);
      tip.hidden = false;
      tipOwner = this;
      let px = e.clientX + 16, py = e.clientY + 16;
      if (px + tip.offsetWidth > innerWidth - 8) px = e.clientX - tip.offsetWidth - 16;
      if (py + tip.offsetHeight > innerHeight - 8) py = innerHeight - tip.offsetHeight - 8;
      tip.style.left = Math.max(4, px) + 'px';
      tip.style.top = Math.max(4, py) + 'px';
    }

    /** Drag-zoom over steps, like the line charts. */
    onDown(e) {
      const geo = this.geo;
      if (!geo || e.button !== 0) return;
      const box = this.canvas.getBoundingClientRect();
      const clamp = (clientX) => Math.min(geo.left + geo.pw, Math.max(geo.left, clientX - box.left));
      const from = clamp(e.clientX);
      const span = (ev) => [Math.min(from, clamp(ev.clientX)), Math.max(from, clamp(ev.clientX))];
      const move = (ev) => {
        const [a, b] = span(ev);
        Object.assign(this.select.style, { left: a + 'px', top: geo.top + 'px', width: b - a + 'px', height: geo.ph + 'px' });
        this.select.hidden = b - a < 4;
      };
      const up = (ev) => {
        removeEventListener('mousemove', move);
        removeEventListener('mouseup', up);
        this.select.hidden = true;
        const [a, b] = span(ev);
        if (b - a < 4) return;
        const step = (x) => geo.x0 + ((x - geo.left) / geo.pw) * (geo.x1 - geo.x0);
        this.range = [step(a), step(b)];
        this.load(true);
      };
      addEventListener('mousemove', move);
      addEventListener('mouseup', up);
    }
  }

  const STACK_NAMED = { good: '--good', warning: '--warning', critical: '--critical', neutral: '--neutral' };

  /** Keys as areas stacked over the steps, the first key at the bottom. */
  class Stack extends KeyedPanel {
    constructor(el) {
      super(el);
      this.u = null;
      this.legend = document.createElement('div');
      this.legend.className = 'stack-legend';
      this.plotEl.before(this.legend);
    }

    destroy() {
      if (this.u) this.u.destroy();
      this.u = null;
      if (tipOwner === this) tip.hidden = true;
    }

    resize(box) {
      if (this.u) this.u.setSize({ width: box.width, height: box.height });
    }

    swatch(k) {
      const sw = document.createElement('span');
      sw.className = 'sq';
      sw.style.background = this.colors[k];
      return sw;
    }

    draw(res) {
      this.res = res;
      this.destroy();
      this.legend.replaceChildren();
      if (!this.has(res)) return;
      const cols = res.steps.length, rows = res.keys.length;
      // Keys without a colour of their own take the palette in order, and grey once it runs out.
      let slot = 0;
      this.colors = res.keys.map((_, k) => {
        const c = res.colors[k];
        if (c && c.startsWith('#')) return c;
        if (c && STACK_NAMED[c]) return css(STACK_NAMED[c]);
        return css(slot < 8 ? '--s' + slot++ : '--neutral');
      });
      this.own = res.keys.map(() => new Array(cols).fill(0));
      for (let i = 0; i < res.v.length; i++) this.own[res.k[i]][res.c[i]] = res.v[i];
      const tops = [];
      let acc = new Array(cols).fill(0);
      for (let k = 0; k < rows; k++) {
        acc = acc.map((v, c) => v + this.own[k][c]);
        tops.push(acc);
      }
      for (let k = 0; k < rows; k++) {
        const item = document.createElement('span');
        item.append(this.swatch(k), res.keys[k]);
        this.legend.append(item);
      }

      const ink2 = css('--ink-2'), grid = css('--grid'), axis = css('--axis'), surface = css('--surface');
      const font = '11px system-ui, -apple-system, "Segoe UI", sans-serif';
      // Drawn from the tallest total down, so each area covers the part of the one before it.
      const order = [...res.keys.keys()].reverse();
      const hi = res.domain ? res.domain[1] : null;
      this.u = new uPlot(
        {
          width: this.plotEl.clientWidth || 600,
          height: this.plotEl.clientHeight || 230,
          legend: { show: false },
          cursor: {
            drag: { x: true, y: false, setScale: false },
            sync: { key: 'piste-step', filters: { pub: (type) => type === 'mousemove' || type === 'mouseleave' } },
            points: { show: false },
          },
          scales: { x: { time: false }, y: { range: (u, min, max) => [res.domain ? res.domain[0] : 0, hi ?? (max > 0 ? max * 1.05 : 1)] } },
          series: [
            {},
            ...order.map((k) => ({
              label: res.keys[k],
              fill: this.colors[k],
              stroke: surface,
              width: 2,
              points: { show: cols <= 60, size: 5, stroke: surface, fill: this.colors[k] },
            })),
          ],
          axes: [
            {
              stroke: ink2,
              font,
              size: 30,
              grid: { show: false },
              ticks: { stroke: axis, width: 1, size: 4 },
              values: (u, vals) => vals.map((v) => fmtNum(v)),
            },
            { stroke: ink2, font, size: 56, grid: { stroke: grid, width: 1 }, ticks: { show: false }, values: (u, vals) => vals.map((v) => fmtNum(v)) },
          ],
          hooks: { setSelect: [(u) => Chart.prototype.onSelect.call(this, u)], setCursor: [(u) => this.onCursor(u)] },
        },
        [res.steps, ...order.map((k) => tops[k])],
        this.plotEl,
      );
      this.u.over.addEventListener('dblclick', () => {
        if (!this.range) return;
        this.range = null;
        this.load(true);
      });
    }

    onCursor(u) {
      const { left, top, idx } = u.cursor;
      if (idx == null || left < 0 || !u.over.matches(':hover')) {
        if (tipOwner === this) tip.hidden = true;
        return;
      }
      const head = document.createElement('div');
      head.className = 'tip-x';
      head.textContent = 'step ' + this.res.steps[idx].toLocaleString();
      const rows = [head];
      // listed as stacked: the top area first
      for (let k = this.res.keys.length - 1; k >= 0; k--) {
        const row = document.createElement('div');
        row.className = 'tip-row';
        const val = document.createElement('span');
        val.className = 'tip-val';
        val.textContent = fmtNum(this.own[k][idx], 5);
        const name = document.createElement('span');
        name.className = 'tip-name';
        name.textContent = this.res.keys[k];
        row.append(this.swatch(k), val, name);
        rows.push(row);
      }
      tip.replaceChildren(...rows);
      tip.hidden = false;
      tipOwner = this;
      const box = u.over.getBoundingClientRect();
      let px = box.left + left + 16, py = box.top + top + 16;
      if (px + tip.offsetWidth > innerWidth - 8) px = box.left + left - tip.offsetWidth - 16;
      if (py + tip.offsetHeight > innerHeight - 8) py = innerHeight - tip.offsetHeight - 8;
      tip.style.left = Math.max(4, px) + 'px';
      tip.style.top = Math.max(4, py) + 'px';
    }
  }

  // Charts only fetch once scrolled near the viewport.
  const io = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        const c = charts.get(e.target);
        if (!c) continue;
        c.visible = e.isIntersecting;
        if (c.visible && c.stale) c.load(false);
      }
    },
    { rootMargin: '300px' },
  );
  const ro = new ResizeObserver((entries) => {
    for (const e of entries) {
      const c = charts.get(e.target.parentElement);
      if (c && e.contentRect.width > 0) c.resize(e.contentRect);
    }
  });

  function destroyCharts() {
    for (const c of charts.values()) {
      c.dead = true;
      c.destroy();
      io.unobserve(c.el);
      ro.unobserve(c.plotEl);
    }
    charts.clear();
  }

  function buildCharts() {
    for (const el of $$('.chart', panel)) {
      const c = !el.classList.contains('keyed') ? new Chart(el) : el.dataset.kind === 'stack' ? new Stack(el) : new Heat(el);
      charts.set(el, c);
      io.observe(el);
      ro.observe(c.plotEl);
    }
    applyFilter();
  }

  function refreshCharts(user) {
    for (const c of charts.values()) {
      if (c.visible) c.load(user);
      else c.stale = true;
    }
  }

  function applyFilter() {
    const q = $('#ctl-filter').value.trim().toLowerCase();
    for (const c of charts.values()) c.el.classList.toggle('filtered', !!q && !c.metric.toLowerCase().includes(q));
  }

  // ---------------------------------------------------------------- media

  const mediaState = {}; // key -> {step: number|null (null = latest), all: bool}

  function activate(tile) {
    const m = $('[data-src]', tile);
    if (!m) return;
    m.src = m.dataset.src;
    m.removeAttribute('data-src');
  }

  function initMedia() {
    for (const sec of $$('.mkey', panel)) {
      const key = $('h3', sec).textContent;
      const st = mediaState[key] || (mediaState[key] = { step: null, all: false });
      const tiles = $$('.tile', sec);
      const steps = [...new Set(tiles.map((t) => +t.dataset.step))].sort((a, b) => a - b);
      const slider = $('.step-slider', sec), out = $('.step-out', sec), all = $('.all-steps', sec);
      slider.max = steps.length - 1;
      let idx = steps.length - 1;
      if (st.step != null) while (idx > 0 && steps[idx] > st.step) idx--;
      slider.value = idx;
      all.checked = st.all;
      const apply = () => {
        const s = steps[+slider.value];
        out.textContent = all.checked ? 'all' : s.toLocaleString();
        slider.disabled = all.checked;
        // Per run, show what it had logged most recently at the chosen step.
        const best = new Map();
        for (const t of tiles) {
          const ts = +t.dataset.step;
          if (ts <= s && (best.get(t.dataset.run) ?? -Infinity) < ts) best.set(t.dataset.run, ts);
        }
        for (const t of tiles) {
          const show = all.checked || best.get(t.dataset.run) === +t.dataset.step;
          t.hidden = !show;
          if (show) activate(t);
          else $('video', t)?.pause();
        }
      };
      slider.oninput = () => {
        st.step = +slider.value === steps.length - 1 ? null : steps[+slider.value];
        apply();
      };
      all.onchange = () => {
        st.all = all.checked;
        apply();
      };
      apply();
    }
  }

  // ---------------------------------------------------------------- panel

  let panelSeq = 0;
  let panelKey = '';

  function panelUrl() {
    const ids = selIds().join(',');
    if (S.tab === 'charts') return '/frag/charts?runs=' + ids;
    if (S.tab === 'media') return '/frag/media?runs=' + ids;
    return fixed != null ? '/frag/overview?run=' + fixed : '/frag/table?project=' + encodeURIComponent(project);
  }

  /** Fetch the current tab's fragment; re-render only if it changed. */
  async function loadPanel(user) {
    const seq = ++panelSeq;
    const tab = S.tab;
    let html;
    try {
      const r = await fetch(panelUrl());
      if (!r.ok) return;
      html = await r.text();
    } catch {
      return;
    }
    if (seq !== panelSeq) return;
    const key = tab + '|' + html;
    if (key === panelKey) {
      if (tab === 'charts') refreshCharts(user);
      return;
    }
    panelKey = key;
    const scroller = $('.table-wrap', panel);
    const scrollLeft = scroller ? scroller.scrollLeft : 0;
    destroyCharts();
    panel.innerHTML = html;
    fmtTimes(panel);
    if (tab === 'charts') buildCharts();
    else if (tab === 'media') initMedia();
    else if ($('.table-wrap', panel)) $('.table-wrap', panel).scrollLeft = scrollLeft;
  }

  function showTab() {
    for (const b of $$('.tab')) b.classList.toggle('on', b.dataset.tab === S.tab);
    $('#chart-controls').hidden = S.tab !== 'charts';
  }

  // ---------------------------------------------------------------- wiring

  for (const b of $$('.tab')) {
    b.addEventListener('click', () => {
      S.tab = b.dataset.tab;
      store.set('tab', S.tab);
      showTab();
      loadPanel(true);
    });
  }

  const ctlX = $('#ctl-x'), ctlSmooth = $('#ctl-smooth'), ctlSmoothOut = $('#ctl-smooth-out'), ctlLog = $('#ctl-log');
  ctlX.value = S.x;
  ctlSmooth.value = S.smooth;
  ctlSmoothOut.textContent = (+S.smooth).toFixed(2);
  ctlLog.checked = S.log;
  ctlX.addEventListener('change', () => {
    S.x = ctlX.value;
    store.set('x', S.x);
    for (const c of charts.values()) c.range = null;
    refreshCharts(true);
  });
  ctlSmooth.addEventListener('input', () => {
    S.smooth = +ctlSmooth.value;
    ctlSmoothOut.textContent = S.smooth.toFixed(2);
    store.set('smooth', S.smooth);
    refreshCharts(true);
  });
  ctlLog.addEventListener('change', () => {
    S.log = ctlLog.checked;
    store.set('log', S.log);
    refreshCharts(true);
  });
  $('#ctl-filter').addEventListener('input', applyFilter);

  runsEl.addEventListener('change', (e) => {
    if (!e.target.matches('input[type=checkbox]')) return;
    const next = new Set(sel || []);
    if (e.target.checked) next.add(+e.target.value);
    else next.delete(+e.target.value);
    setSel(next);
  });
  if (runq) runq.addEventListener('input', applyRunUI);
  const visibleIds = () => $$('.run', runsEl).filter((el) => !el.hidden).map((el) => +el.dataset.id);
  $('#sel-all')?.addEventListener('click', () => setSel(new Set([...(sel || []), ...visibleIds()])));
  $('#sel-none')?.addEventListener('click', () => {
    const drop = new Set(visibleIds());
    setSel(new Set([...(sel || [])].filter((id) => !drop.has(id))));
  });

  // The run list re-renders every few seconds; refresh the panel while
  // anything it shows is still running, and once more after it stops.
  let wasLive = false;
  runsEl.addEventListener('htmx:afterSwap', () => {
    readRuns();
    if (document.hidden) return;
    const shown = S.tab === 'table' && fixed == null ? [...runs.keys()] : selIds();
    const live = shown.some((id) => runs.get(id).state === 'running');
    if (live || wasLive) loadPanel(false);
    wasLive = live;
  });

  matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => {
    theme++;
    refreshCharts(false);
  });

  readRuns();
  showTab();
  loadPanel(true);
})();
