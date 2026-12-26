// Thin Browser-Tab UI talking exclusively to photodeck-headless via JSON-RPC + HTTP media endpoints.
// Milestone 2: Virtualized 100k Grid, Photo Tray (Hold Selection), A/A & A/B Compare,
// Batch Edit & Copy/Paste FX, Duplicate Finder, Video Player + Trim + Snapshot, Export & Safe Baked Save.

class RpcClient {
  constructor() {
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.ws = null;
    this.connected = false;
    this.connect();
  }

  connect() {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const ws = new WebSocket(`${proto}//${location.host}/ws`);
    this.ws = ws;

    ws.onopen = () => {
      this.connected = true;
      this.emit("connection", true);
    };

    ws.onclose = () => {
      this.connected = false;
      this.emit("connection", false);
      setTimeout(() => this.connect(), 1500);
    };

    ws.onmessage = (ev) => {
      const msg = JSON.parse(ev.data);
      if (typeof msg.id === "number") {
        const entry = this.pending.get(msg.id);
        if (entry) {
          this.pending.delete(msg.id);
          if (msg.error) entry.reject(new Error(msg.error.message));
          else entry.resolve(msg.result);
        }
      } else if (msg.event) {
        this.emit(msg.event, msg.params);
      }
    };
  }

  on(event, fn) {
    if (!this.listeners.has(event)) this.listeners.set(event, []);
    this.listeners.get(event).push(fn);
  }

  emit(event, payload) {
    for (const fn of this.listeners.get(event) || []) fn(payload);
  }

  async call(method, params = {}) {
    const id = this.nextId++;
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      return new Promise((resolve, reject) => {
        this.pending.set(id, { resolve, reject });
        this.ws.send(JSON.stringify({ id, method, params }));
      });
    }
    const res = await fetch("/api/rpc", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id, method, params }),
    });
    const data = await res.json();
    if (data.error) throw new Error(data.error.message);
    return data.result;
  }
}

const rpc = new RpcClient();

const state = {
  folders: [],
  photos: [],
  photoById: new Map(),
  activeFolderId: "",
  query: "",
  starredOnly: false,
  editedOnly: false,
  videosOnly: false,
  rawOnly: false,
  duplicatesMode: false,
  duplicates: [],
  selectedId: null,
  heldIds: new Set(),
  clipboardOps: null,
  thumbSize: 180,
  mode: "library", // "library" | "editor"
  currentPhoto: null,
  currentOps: [],
  undoStack: [],
  redoStack: [],
  compareMode: "none", // "none" | "original" | "aa" | "ab"
  comparePartnerId: null,
  zoom1to1: false,
  cropMode: false,
  cropRatio: 0,
  cropRect: null,
  exportTargetIds: [],
};

const $ = (id) => document.getElementById(id);

// --- Bootstrap & Live Events ---

rpc.on("connection", (ok) => {
  if (ok) refreshAll();
  else $("status-badge").textContent = "Reconnecting…";
});

rpc.on("Library.changed", () => refreshAll());
rpc.on("Photo.updated", (summary) => {
  state.photoById.set(summary.id, summary);
  const idx = state.photos.findIndex((p) => p.id === summary.id);
  const prev = idx >= 0 ? state.photos[idx] : null;
  if (idx >= 0) {
    state.photos[idx] = summary;
    if (!prev || prev.edit_hash !== summary.edit_hash || prev.starred !== summary.starred || prev.caption !== summary.caption || prev.mtime !== summary.mtime) {
      renderVirtualGrid(true);
    }
  }
  if (state.heldIds.has(summary.id)) renderTray();
  if (state.currentPhoto && state.currentPhoto.id === summary.id) {
    const changed = state.currentPhoto.edit_hash !== summary.edit_hash || state.currentPhoto.mtime !== summary.mtime || state.currentPhoto.has_backup !== summary.has_backup;
    state.currentPhoto = summary;
    updateViewerStar();
    updateRestoreBackupBtn();
    if (changed) updateViewerStage();
  }
});

async function refreshAll() {
  const [status, folders] = await Promise.all([
    rpc.call("Library.getStatus"),
    rpc.call("Library.listFolders"),
  ]);
  state.folders = folders;
  $("status-badge").textContent = `${status.photos_found} items · ${status.folders_found} folders (${status.elapsed_ms}ms)`;
  $("all-photos-count").textContent = String(status.photos_found);
  $("roots-footer").textContent = status.roots.length
    ? `Watching: ${status.roots.join(", ")}`
    : "No watched folders";
  renderFolders();
  if (state.duplicatesMode) await loadDuplicates();
  else await refreshPhotos();
}

async function refreshPhotos() {
  const photos = await rpc.call("Library.listPhotos", {
    folder_id: state.activeFolderId || null,
    query: state.query || null,
    starred_only: state.starredOnly,
    edited_only: state.editedOnly,
    videos_only: state.videosOnly,
    raw_only: state.rawOnly,
  });
  state.photos = photos;
  for (const p of photos) state.photoById.set(p.id, p);
  renderVirtualGrid(true);
  renderTray();
}

// --- Folders Sidebar ---

function renderFolders() {
  const list = $("folder-list");
  list.innerHTML = "";
  const allBtn = document.querySelector('.folder-item[data-folder-id=""]');
  allBtn.classList.toggle("active", !state.duplicatesMode && state.activeFolderId === "");

  for (const f of state.folders) {
    const btn = document.createElement("button");
    btn.className = "folder-item" + (!state.duplicatesMode && state.activeFolderId === f.id ? " active" : "");
    btn.dataset.folderId = f.id;
    btn.title = f.path;
    btn.innerHTML = `<span class="folder-name">${escapeHtml(f.name)}</span><span class="folder-count">${f.photo_count}</span>`;
    btn.onclick = () => {
      state.duplicatesMode = false;
      $("btn-duplicates").classList.remove("active");
      $("duplicates-view").classList.add("hidden");
      $("vgrid-spacer").classList.remove("hidden");
      state.activeFolderId = f.id;
      renderFolders();
      refreshPhotos();
    };
    list.appendChild(btn);
  }
}

// --- Virtualized Grid (Handles 100k+ Photos Smoothly) ---

let vgridRaf = 0;
let lastRangeKey = "";

function scheduleVirtualGrid(force = false) {
  if (force) lastRangeKey = "";
  if (vgridRaf) return;
  vgridRaf = requestAnimationFrame(() => {
    vgridRaf = 0;
    renderVirtualGrid(force);
  });
}

function renderVirtualGrid(force = false) {
  if (state.duplicatesMode) return;
  const pane = $("grid-pane");
  const spacer = $("vgrid-spacer");
  const layer = $("vgrid-layer");
  const empty = $("empty-state");

  const count = state.photos.length;
  if (count === 0) {
    empty.classList.remove("hidden");
    spacer.style.height = "0px";
    layer.innerHTML = "";
    lastRangeKey = "";
    return;
  }
  empty.classList.add("hidden");

  const gap = 12;
  const availW = Math.max(240, pane.clientWidth - 28);
  const targetW = state.thumbSize;
  const cols = Math.max(1, Math.floor((availW + gap) / (targetW + gap)));
  const cardW = Math.floor((availW - gap * (cols - 1)) / cols);
  const thumbH = Math.round(cardW * 0.75);
  const cardH = thumbH + 28;
  const rowStride = cardH + gap;
  const totalRows = Math.ceil(count / cols);
  const totalH = Math.max(0, totalRows * rowStride - gap);

  spacer.style.height = `${totalH}px`;

  const scrollTop = pane.scrollTop;
  const viewH = pane.clientHeight || 800;
  const overscan = 2;
  const startRow = Math.max(0, Math.floor(scrollTop / rowStride) - overscan);
  const endRow = Math.min(totalRows, Math.ceil((scrollTop + viewH) / rowStride) + overscan);

  const rangeKey = `${cols}:${cardW}:${startRow}:${endRow}:${count}`;
  if (!force && rangeKey === lastRangeKey) return;
  lastRangeKey = rangeKey;

  const frag = document.createDocumentFragment();
  const startIdx = startRow * cols;
  const endIdx = Math.min(count, endRow * cols);

  for (let i = startIdx; i < endIdx; i++) {
    const p = state.photos[i];
    const row = Math.floor(i / cols);
    const col = i % cols;
    const x = col * (cardW + gap);
    const y = row * rowStride;

    const card = document.createElement("div");
    const isHeld = state.heldIds.has(p.id);
    card.className = "photo-card" + (state.selectedId === p.id ? " selected" : "") + (isHeld ? " held" : "");
    card.style.left = `${x}px`;
    card.style.top = `${y}px`;
    card.style.width = `${cardW}px`;
    card.style.height = `${cardH}px`;
    card.dataset.id = p.id;

    const badges = [];
    if (p.kind === "video") badges.push('<span class="pill video">▶ VIDEO</span>');
    else if (p.kind === "raw") badges.push('<span class="pill raw">RAW</span>');
    if (p.starred) badges.push('<span class="pill star">★</span>');
    if (p.has_edits) badges.push('<span class="pill">✎</span>');

    const label = p.caption ? `${p.caption} (${p.filename})` : p.filename;
    const src = `/api/thumb/${p.id}?w=360&h=${encodeURIComponent(p.edit_hash)}&m=${p.mtime}`;

    card.innerHTML = `
      <div class="thumb-wrap">
        <img src="${src}" loading="lazy" decoding="async" alt="${escapeHtml(p.filename)}" />
        <button class="card-hold-btn" title="Hold in Photo Tray">${isHeld ? "✓" : "+"}</button>
        <div class="thumb-badges">${badges.join("")}</div>
      </div>
      <div class="card-meta" title="${escapeHtml(label)}">${escapeHtml(label)}</div>
    `;

    card.querySelector(".card-hold-btn").onclick = (ev) => {
      ev.stopPropagation();
      toggleHold(p.id);
    };
    card.onclick = () => {
      state.selectedId = p.id;
      for (const el of layer.querySelectorAll(".photo-card.selected")) el.classList.remove("selected");
      card.classList.add("selected");
    };
    card.ondblclick = () => openEditor(p.id);
    frag.appendChild(card);
  }

  layer.innerHTML = "";
  layer.appendChild(frag);
}

// --- Photo Tray (Hold Selection) ---

function toggleHold(photoId) {
  if (state.heldIds.has(photoId)) state.heldIds.delete(photoId);
  else state.heldIds.add(photoId);
  renderTray();
  renderVirtualGrid(true);
  if (state.currentPhoto?.id === photoId) {
    $("btn-hold-current").classList.toggle("active", state.heldIds.has(photoId));
  }
}

function renderTray() {
  const tray = $("photo-tray");
  const ids = Array.from(state.heldIds);
  if (ids.length === 0) {
    tray.classList.add("hidden");
    return;
  }
  tray.classList.remove("hidden");
  $("tray-count").textContent = `${ids.length} held`;
  $("btn-tray-compare").disabled = ids.length < 2;

  const thumbs = $("tray-thumbs");
  thumbs.innerHTML = "";
  for (const id of ids) {
    const p = state.photoById.get(id);
    if (!p) continue;
    const el = document.createElement("div");
    el.className = "tray-thumb";
    el.title = `${p.filename} (click to open, right-click to remove)`;
    el.innerHTML = `<img src="/api/thumb/${p.id}?w=120&h=${encodeURIComponent(p.edit_hash)}&m=${p.mtime}" alt="" />`;
    el.onclick = () => openEditor(p.id);
    el.oncontextmenu = (e) => {
      e.preventDefault();
      toggleHold(p.id);
    };
    thumbs.appendChild(el);
  }
}

// --- Duplicates View ---

async function loadDuplicates() {
  const view = $("duplicates-view");
  view.innerHTML = '<div class="empty-state">Scanning for exact byte duplicates…</div>';
  const groups = await rpc.call("Library.findDuplicates");
  state.duplicates = groups;
  if (groups.length === 0) {
    view.innerHTML = '<div class="empty-state"><h3>No exact duplicates found</h3><p>All indexed files have unique content hashes.</p></div>';
    return;
  }
  const totalWasted = groups.reduce((acc, g) => acc + g.size_bytes * (g.photos.length - 1), 0);
  view.innerHTML = `<div class="muted-note">Found <strong>${groups.length}</strong> duplicate groups (~<strong>${formatBytes(totalWasted)}</strong> reclaimable). Click any item to inspect.</div>`;
  for (const g of groups) {
    for (const p of g.photos) state.photoById.set(p.id, p);
    const box = document.createElement("div");
    box.className = "dupe-group";
    box.innerHTML = `
      <div class="dupe-header">
        <strong>${g.photos.length} identical copies · ${formatBytes(g.size_bytes)} each</strong>
        <span>BLAKE3: ${g.hash.slice(0, 12)}…</span>
      </div>
      <div class="dupe-row"></div>
    `;
    const row = box.querySelector(".dupe-row");
    for (const p of g.photos) {
      const card = document.createElement("div");
      card.className = "dupe-item";
      card.title = p.path;
      card.innerHTML = `
        <img src="/api/thumb/${p.id}?w=240&h=${encodeURIComponent(p.edit_hash)}&m=${p.mtime}" loading="lazy" alt="" />
        <div class="dupe-item-path">${escapeHtml(p.path)}</div>
      `;
      card.onclick = () => openEditor(p.id);
      row.appendChild(card);
    }
    view.appendChild(box);
  }
}

// --- 1-Up Viewer, Video Player & Non-Destructive Editor ---

let lastRenderedUrl = "";

async function openEditor(photoId, initialCompareMode = "none", partnerId = null) {
  state.mode = "editor";
  state.selectedId = photoId;
  state.compareMode = initialCompareMode;
  state.comparePartnerId = partnerId;
  state.cropMode = false;
  lastRenderedUrl = "";

  $("crop-overlay").classList.add("hidden");
  $("crop-controls").classList.add("hidden");
  $("btn-crop-mode").classList.remove("active");

  $("library-view").classList.add("hidden");
  $("editor-view").classList.remove("hidden");
  $("btn-back-library").classList.remove("hidden");
  $("thumb-zoom-wrap").classList.add("hidden");

  const details = await rpc.call("Metadata.getDetails", { photo_id: photoId });
  state.currentPhoto = details.summary;
  state.photoById.set(details.summary.id, details.summary);
  state.currentOps = structuredClone(details.edits.ops || []);
  state.undoStack = [];
  state.redoStack = [];

  $("viewer-filename").textContent = details.summary.filename;
  $("caption-input").value = details.summary.caption || "";
  $("btn-hold-current").classList.toggle("active", state.heldIds.has(photoId));
  updateViewerCounter();
  updateViewerStar();
  updateRestoreBackupBtn();

  const isVideo = details.summary.kind === "video";
  $("video-panel").classList.toggle("hidden", !isVideo);
  document.querySelector(".edit-tabs").classList.toggle("hidden", isVideo);
  if (isVideo) {
    for (const p of document.querySelectorAll("#tab-basic, #tab-tuning, #tab-effects")) p.classList.add("hidden");
  } else {
    const activeTab = document.querySelector(".edit-tab.active")?.dataset.tab || "basic";
    for (const p of document.querySelectorAll("#tab-basic, #tab-tuning, #tab-effects")) {
      p.classList.toggle("hidden", p.id !== `tab-${activeTab}`);
    }
  }

  syncSlidersFromOps();
  renderStackChips();
  renderExif(details);
  updateViewerStage();
}

function closeEditor() {
  state.mode = "library";
  state.cropMode = false;
  const vid = $("viewer-video");
  vid.pause();
  vid.removeAttribute("src");
  $("editor-view").classList.add("hidden");
  $("library-view").classList.remove("hidden");
  $("btn-back-library").classList.add("hidden");
  $("thumb-zoom-wrap").classList.remove("hidden");
  scheduleVirtualGrid(true);
}

function updateViewerCounter() {
  const idx = state.photos.findIndex((p) => p.id === state.currentPhoto?.id);
  $("viewer-counter").textContent = idx >= 0 ? `${idx + 1} / ${state.photos.length}` : "—";
}

function updateViewerStar() {
  const starred = Boolean(state.currentPhoto?.starred);
  $("btn-star").textContent = starred ? "★ Starred" : "☆ Star";
  $("btn-star").classList.toggle("active", starred);
}

function updateRestoreBackupBtn() {
  const p = state.currentPhoto;
  const showRestore = Boolean(p && p.has_backup);
  $("btn-restore-orig").classList.toggle("hidden", !showRestore);
  $("btn-save-baked").classList.toggle("hidden", !p || p.kind !== "photo");
}

function pickComparePartnerId() {
  if (state.comparePartnerId && state.comparePartnerId !== state.currentPhoto?.id) {
    return state.comparePartnerId;
  }
  const heldOther = Array.from(state.heldIds).find((id) => id !== state.currentPhoto?.id);
  if (heldOther) return heldOther;
  const idx = state.photos.findIndex((p) => p.id === state.currentPhoto?.id);
  if (idx >= 0 && state.photos.length > 1) {
    return state.photos[(idx + 1) % state.photos.length].id;
  }
  return state.currentPhoto?.id;
}

function updateViewerStage() {
  const p = state.currentPhoto;
  if (!p) return;

  $("btn-compare").classList.toggle("active", state.compareMode === "original");
  $("btn-aa-split").classList.toggle("active", state.compareMode === "aa");
  $("btn-ab-split").classList.toggle("active", state.compareMode === "ab");
  $("compare-badge").classList.toggle("hidden", state.compareMode !== "original");

  // Video mode
  if (p.kind === "video") {
    $("image-stage").classList.add("hidden");
    $("compare-stage").classList.add("hidden");
    $("video-stage").classList.remove("hidden");
    const vid = $("viewer-video");
    const mediaUrl = `/api/media/${p.id}`;
    if (!vid.src.endsWith(mediaUrl)) {
      vid.src = mediaUrl;
    }
    updateVideoTrimStatus();
    return;
  }

  $("video-stage").classList.add("hidden");

  // Side-by-side compare (A/A or A/B)
  if (state.compareMode === "aa" || state.compareMode === "ab") {
    $("image-stage").classList.add("hidden");
    $("compare-stage").classList.remove("hidden");
    if (state.compareMode === "aa") {
      $("compare-label-left").textContent = "ORIGINAL";
      $("compare-label-right").textContent = "EDITED";
      $("compare-img-left").src = `/api/original/${p.id}?w=1400&m=${p.mtime}`;
      $("compare-img-right").src = `/api/preview/${p.id}?w=1400&h=${encodeURIComponent(p.edit_hash)}&m=${p.mtime}`;
    } else {
      const partnerId = pickComparePartnerId();
      const partner = state.photoById.get(partnerId) || p;
      $("compare-label-left").textContent = `A: ${p.filename}`;
      $("compare-label-right").textContent = `B: ${partner.filename}`;
      $("compare-img-left").src = `/api/preview/${p.id}?w=1400&h=${encodeURIComponent(p.edit_hash)}&m=${p.mtime}`;
      $("compare-img-right").src = `/api/preview/${partner.id}?w=1400&h=${encodeURIComponent(partner.edit_hash)}&m=${partner.mtime}`;
    }
    loadHistogram(p.id, p.edit_hash);
    return;
  }

  // Standard 1-up view (or full-frame Original toggle)
  $("compare-stage").classList.add("hidden");
  $("image-stage").classList.remove("hidden");
  const endpoint = state.compareMode === "original" ? "original" : "preview";
  const url = `/api/${endpoint}/${p.id}?w=1600&h=${encodeURIComponent(p.edit_hash)}&m=${p.mtime}`;
  if (url === lastRenderedUrl) return;
  lastRenderedUrl = url;
  $("viewer-img").src = url;
  loadHistogram(p.id, p.edit_hash);
}

function updateVideoTrimStatus() {
  const trim = state.currentOps.find((o) => o.type === "video_trim");
  if (!trim) {
    $("vid-trim-status").textContent = "No trim points set";
  } else {
    const endTxt = trim.end_sec != null ? `${trim.end_sec.toFixed(1)}s` : "end";
    $("vid-trim-status").textContent = `Trim: ${trim.start_sec.toFixed(1)}s → ${endTxt}`;
  }
}

async function loadHistogram(photoId, editHash) {
  try {
    const res = await fetch(`/api/histogram/${photoId}?h=${encodeURIComponent(editHash)}`);
    if (!res.ok) return;
    const hist = await res.json();
    drawHistogram(hist);
  } catch (_) {}
}

function drawHistogram(hist) {
  const canvas = $("histogram-canvas");
  const ctx = canvas.getContext("2d");
  const w = canvas.width;
  const h = canvas.height;
  ctx.clearRect(0, 0, w, h);

  let maxVal = 1;
  for (let i = 2; i < 254; i++) {
    maxVal = Math.max(maxVal, hist.r[i], hist.g[i], hist.b[i]);
  }

  const drawChannel = (arr, color) => {
    ctx.beginPath();
    ctx.moveTo(0, h);
    for (let i = 0; i < 256; i++) {
      const x = (i / 255) * w;
      const y = h - Math.min(1, arr[i] / maxVal) * (h - 6);
      ctx.lineTo(x, y);
    }
    ctx.lineTo(w, h);
    ctx.closePath();
    ctx.fillStyle = color;
    ctx.fill();
  };

  ctx.globalCompositeOperation = "screen";
  drawChannel(hist.r, "rgba(235, 77, 75, 0.55)");
  drawChannel(hist.g, "rgba(46, 204, 113, 0.55)");
  drawChannel(hist.b, "rgba(52, 152, 219, 0.55)");
  ctx.globalCompositeOperation = "source-over";
}

function renderExif(details) {
  const dl = $("exif-list");
  const s = details.summary;
  const e = details.exif || {};
  const rows = [
    ["Type", s.kind.toUpperCase()],
    ["Dimensions", s.width && s.height ? `${s.width} × ${s.height}` : "—"],
    ["File Size", formatBytes(s.size_bytes)],
    ["Date", e.date_taken || new Date(s.mtime * 1000).toLocaleDateString()],
    ["Camera", [e.make, e.model].filter(Boolean).join(" ") || "—"],
    ["Exposure", [e.focal_length, e.aperture, e.exposure_time, e.iso ? `ISO ${e.iso}` : ""].filter(Boolean).join(" · ") || "—"],
  ];
  dl.innerHTML = rows.map(([k, v]) => `<dt>${k}</dt><dd title="${escapeHtml(v)}">${escapeHtml(v)}</dd>`).join("");
}

// --- Edit Stack Mutations ---

async function commitOps(newOps, pushUndo = true) {
  if (!state.currentPhoto) return;
  if (pushUndo) {
    state.undoStack.push(structuredClone(state.currentOps));
    state.redoStack = [];
  }
  state.currentOps = newOps;
  renderStackChips();
  syncSlidersFromOps();
  if (state.currentPhoto.kind === "video") updateVideoTrimStatus();

  const updated = await rpc.call("Edit.setStack", {
    photo_id: state.currentPhoto.id,
    ops: state.currentOps,
  });
  state.currentPhoto = updated;
  updateViewerStage();
}

function upsertOp(type, op, isZero = false) {
  const next = structuredClone(state.currentOps);
  const idx = next.findIndex((o) => o.type === type);
  if (isZero) {
    if (idx >= 0) next.splice(idx, 1);
  } else if (idx >= 0) {
    next[idx] = op;
  } else {
    next.push(op);
  }
  commitOps(next);
}

function toggleOneClickOp(type) {
  const next = structuredClone(state.currentOps);
  const idx = next.findIndex((o) => o.type === type);
  if (idx >= 0) next.splice(idx, 1);
  else next.push({ type });
  commitOps(next);
}

function rotatePhoto(deltaTurns) {
  const next = structuredClone(state.currentOps);
  const idx = next.findIndex((o) => o.type === "rotate");
  const cur = idx >= 0 ? next[idx].turns : 0;
  const turns = (cur + deltaTurns + 4) % 4;
  if (turns === 0) {
    if (idx >= 0) next.splice(idx, 1);
  } else if (idx >= 0) {
    next[idx] = { type: "rotate", turns };
  } else {
    next.unshift({ type: "rotate", turns });
  }
  commitOps(next);
}

function renderStackChips() {
  const box = $("edit-stack-chips");
  if (state.currentOps.length === 0) {
    box.innerHTML = '<span style="color:#888;font-size:11.5px;">No edits (original)</span>';
    return;
  }
  box.innerHTML = "";
  state.currentOps.forEach((op, i) => {
    const chip = document.createElement("span");
    chip.className = "op-chip";
    chip.innerHTML = `<span>${formatOpName(op)}</span><button title="Remove">×</button>`;
    chip.querySelector("button").onclick = () => {
      const next = structuredClone(state.currentOps);
      next.splice(i, 1);
      commitOps(next);
    };
    box.appendChild(chip);
  });
}

function formatOpName(op) {
  switch (op.type) {
    case "rotate": return `Rotate ${op.turns * 90}°`;
    case "crop": return "Crop";
    case "straighten": return `Straighten ${op.angle_deg.toFixed(1)}°`;
    case "feeling_lucky": return "Lucky";
    case "auto_contrast": return "Auto Contrast";
    case "auto_color": return "Auto Color";
    case "tuning": return "Tuning";
    case "bw": return "B&W";
    case "sepia": return "Sepia";
    case "warmify": return "Warmify";
    case "saturation": return `Sat ${Math.round(op.amount * 100)}%`;
    case "sharpen": return `Sharpen ${op.amount.toFixed(1)}`;
    case "vignette": return `Vignette ${Math.round(op.strength * 100)}%`;
    case "invert": return "Invert";
    case "video_trim": return `Trim ${op.start_sec.toFixed(1)}s`;
    default: return op.type;
  }
}

function syncSlidersFromOps() {
  const find = (t) => state.currentOps.find((o) => o.type === t);

  const str = find("straighten");
  $("sl-straighten").value = str ? str.angle_deg : 0;
  $("val-straighten").textContent = `${Number($("sl-straighten").value).toFixed(1)}°`;

  const tun = find("tuning") || { fill_light: 0, highlights: 0, shadows: 0, color_temp: 0 };
  $("sl-fill").value = tun.fill_light;
  $("val-fill").textContent = `${Math.round(tun.fill_light * 100)}%`;
  $("sl-highlights").value = tun.highlights;
  $("val-highlights").textContent = `${Math.round(tun.highlights * 100)}%`;
  $("sl-shadows").value = tun.shadows;
  $("val-shadows").textContent = `${Math.round(tun.shadows * 100)}%`;
  $("sl-temp").value = tun.color_temp;
  $("val-temp").textContent = `${Math.round(tun.color_temp * 100)}`;

  const sat = find("saturation");
  $("sl-sat").value = sat ? sat.amount : 0;
  $("val-sat").textContent = `${Math.round(Number($("sl-sat").value) * 100)}%`;

  const sh = find("sharpen");
  $("sl-sharpen").value = sh ? sh.amount : 0;
  $("val-sharpen").textContent = Number($("sl-sharpen").value).toFixed(1);

  const vig = find("vignette");
  $("sl-vignette").value = vig ? vig.strength : 0;
  $("val-vignette").textContent = `${Math.round(Number($("sl-vignette").value) * 100)}%`;

  for (const [btnId, type] of [
    ["op-lucky", "feeling_lucky"],
    ["op-autocontrast", "auto_contrast"],
    ["op-autocolor", "auto_color"],
    ["op-bw", "bw"],
    ["op-sepia", "sepia"],
    ["op-warm", "warmify"],
    ["op-invert", "invert"],
  ]) {
    $(btnId).classList.toggle("active", Boolean(find(type)));
  }
}

function readTuningFromSliders() {
  const fill_light = Number($("sl-fill").value);
  const highlights = Number($("sl-highlights").value);
  const shadows = Number($("sl-shadows").value);
  const color_temp = Number($("sl-temp").value);
  const isZero = fill_light === 0 && highlights === 0 && shadows === 0 && Math.abs(color_temp) < 0.001;
  upsertOp("tuning", { type: "tuning", fill_light, highlights, shadows, color_temp }, isZero);
}

// --- Export Dialog ---

function openExportModal(photoIds) {
  if (!photoIds || photoIds.length === 0) return;
  state.exportTargetIds = photoIds;
  $("export-count-label").textContent = photoIds.length === 1 ? "1 item" : `${photoIds.length} items`;
  if (!$("export-dest").value) {
    const first = state.photoById.get(photoIds[0]);
    const dir = first?.path?.split("/").slice(0, -1).join("/") || "/tmp";
    $("export-dest").value = `${dir}/PhotoDeck-Export`;
  }
  $("export-dialog").showModal();
}

// --- Crop Overlay Interaction ---

function initCropOverlay() {
  const overlay = $("crop-overlay");
  const box = $("crop-box");
  let dragging = false;
  let startX = 0;
  let startY = 0;

  overlay.addEventListener("pointerdown", (e) => {
    const r = overlay.getBoundingClientRect();
    dragging = true;
    startX = (e.clientX - r.left) / r.width;
    startY = (e.clientY - r.top) / r.height;
    state.cropRect = { left: startX, top: startY, right: startX, bottom: startY };
    overlay.setPointerCapture(e.pointerId);
  });

  overlay.addEventListener("pointermove", (e) => {
    if (!dragging) return;
    const r = overlay.getBoundingClientRect();
    let curX = Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
    let curY = Math.max(0, Math.min(1, (e.clientY - r.top) / r.height));

    if (state.cropRatio > 0) {
      const dxPx = (curX - startX) * r.width;
      const dyPx = Math.sign(curY - startY || 1) * (Math.abs(dxPx) / state.cropRatio);
      curY = Math.max(0, Math.min(1, startY + dyPx / r.height));
    }

    const left = Math.min(startX, curX);
    const right = Math.max(startX, curX);
    const top = Math.min(startY, curY);
    const bottom = Math.max(startY, curY);
    state.cropRect = { left, top, right, bottom };

    box.style.left = `${left * 100}%`;
    box.style.top = `${top * 100}%`;
    box.style.width = `${(right - left) * 100}%`;
    box.style.height = `${(bottom - top) * 100}%`;
  });

  overlay.addEventListener("pointerup", () => {
    dragging = false;
  });
}

// --- Event Bindings ---

function navigatePhoto(delta) {
  if (!state.currentPhoto || state.photos.length === 0) return;
  const idx = state.photos.findIndex((p) => p.id === state.currentPhoto.id);
  const nextIdx = (idx + delta + state.photos.length) % state.photos.length;
  openEditor(state.photos[nextIdx].id, state.compareMode === "ab" ? "ab" : "none");
}

function wireUI() {
  initCropOverlay();

  // Virtual grid scroll & resize hooks
  $("grid-pane").addEventListener("scroll", () => scheduleVirtualGrid(false), { passive: true });
  new ResizeObserver(() => scheduleVirtualGrid(true)).observe($("grid-pane"));

  document.querySelector('.folder-item[data-folder-id=""]').onclick = () => {
    state.duplicatesMode = false;
    $("btn-duplicates").classList.remove("active");
    $("duplicates-view").classList.add("hidden");
    $("vgrid-spacer").classList.remove("hidden");
    state.activeFolderId = "";
    renderFolders();
    refreshPhotos();
  };

  $("search-input").addEventListener("input", (e) => {
    state.query = e.target.value;
    refreshPhotos();
  });

  const wireToggle = (id, key) => {
    $(id).onclick = () => {
      state[key] = !state[key];
      $(id).classList.toggle("active", state[key]);
      refreshPhotos();
    };
  };
  wireToggle("filter-starred", "starredOnly");
  wireToggle("filter-edited", "editedOnly");
  wireToggle("filter-videos", "videosOnly");
  wireToggle("filter-raw", "rawOnly");

  $("btn-duplicates").onclick = async () => {
    state.duplicatesMode = !state.duplicatesMode;
    $("btn-duplicates").classList.toggle("active", state.duplicatesMode);
    $("duplicates-view").classList.toggle("hidden", !state.duplicatesMode);
    $("vgrid-spacer").classList.toggle("hidden", state.duplicatesMode);
    $("empty-state").classList.add("hidden");
    renderFolders();
    if (state.duplicatesMode) await loadDuplicates();
    else renderVirtualGrid(true);
  };

  $("thumb-size").addEventListener("input", (e) => {
    state.thumbSize = Number(e.target.value);
    scheduleVirtualGrid(true);
  });

  $("btn-rescan").onclick = async () => {
    $("status-badge").textContent = "Scanning…";
    await rpc.call("Library.scan");
    await refreshAll();
  };

  // Tray actions
  $("btn-tray-clear").onclick = () => {
    state.heldIds.clear();
    renderTray();
    renderVirtualGrid(true);
  };
  $("btn-tray-compare").onclick = () => {
    const ids = Array.from(state.heldIds);
    if (ids.length >= 2) openEditor(ids[0], "ab", ids[1]);
  };
  $("btn-tray-paste").onclick = async () => {
    if (!state.clipboardOps) return alert("Copy effects from a photo first (Copy FX in Editor).");
    await rpc.call("Edit.batchApply", {
      photo_ids: Array.from(state.heldIds),
      ops: state.clipboardOps,
      replace: false,
    });
  };
  $("btn-tray-lucky").onclick = () =>
    rpc.call("Edit.batchApply", { photo_ids: Array.from(state.heldIds), ops: [{ type: "feeling_lucky" }], replace: false });
  $("btn-tray-bw").onclick = () =>
    rpc.call("Edit.batchApply", { photo_ids: Array.from(state.heldIds), ops: [{ type: "bw" }], replace: false });
  $("btn-tray-rotate").onclick = () =>
    rpc.call("Edit.batchApply", { photo_ids: Array.from(state.heldIds), ops: [{ type: "rotate", turns: 1 }], replace: false });
  $("btn-tray-export").onclick = () => openExportModal(Array.from(state.heldIds));

  // Add Root Modal
  const openModal = () => {
    $("root-path-input").value = "";
    $("add-root-dialog").showModal();
  };
  $("btn-add-root").onclick = openModal;
  $("btn-empty-add").onclick = openModal;
  $("btn-modal-cancel").onclick = () => $("add-root-dialog").close();
  $("add-root-form").onsubmit = async (e) => {
    e.preventDefault();
    const path = $("root-path-input").value.trim();
    if (!path) return;
    $("add-root-dialog").close();
    try {
      $("status-badge").textContent = "Scanning…";
      await rpc.call("Library.addRoot", { path });
      await refreshAll();
    } catch (err) {
      alert(`Failed to add folder: ${err.message}`);
    }
  };

  // Export Modal
  $("export-quality").addEventListener("input", (e) => {
    $("export-q-val").textContent = e.target.value;
  });
  $("btn-export-cancel").onclick = () => $("export-dialog").close();
  $("export-form").onsubmit = async (e) => {
    e.preventDefault();
    const dest_dir = $("export-dest").value.trim();
    if (!dest_dir) return;
    $("export-dialog").close();
    const maxDimVal = Number($("export-max-dim").value);
    try {
      const res = await rpc.call("Export.toFolder", {
        photo_ids: state.exportTargetIds,
        dest_dir,
        max_dim: maxDimVal > 0 ? maxDimVal : null,
        format: $("export-format").value,
        quality: Number($("export-quality").value),
        rename_sequential: $("export-seq").checked,
        watermark: $("export-watermark").value.trim() || null,
      });
      alert(`Exported ${res.exported} item(s) to:\n${res.dest_dir}` + (res.failed ? `\nFailed: ${res.failed}\n${res.errors.join("\n")}` : ""));
    } catch (err) {
      alert(`Export failed: ${err.message}`);
    }
  };

  // Editor navigation & actions
  $("btn-back-library").onclick = closeEditor;
  $("btn-prev").onclick = () => navigatePhoto(-1);
  $("btn-next").onclick = () => navigatePhoto(1);
  $("btn-rot-cw").onclick = () => rotatePhoto(1);
  $("btn-rot-ccw").onclick = () => rotatePhoto(3);
  $("btn-hold-current").onclick = () => {
    if (state.currentPhoto) toggleHold(state.currentPhoto.id);
  };

  $("btn-star").onclick = async () => {
    if (!state.currentPhoto) return;
    const updated = await rpc.call("Metadata.setStar", {
      photo_id: state.currentPhoto.id,
      starred: !state.currentPhoto.starred,
    });
    state.currentPhoto = updated;
    updateViewerStar();
  };

  $("btn-compare").onclick = () => {
    state.compareMode = state.compareMode === "original" ? "none" : "original";
    lastRenderedUrl = "";
    updateViewerStage();
  };
  $("btn-aa-split").onclick = () => {
    state.compareMode = state.compareMode === "aa" ? "none" : "aa";
    lastRenderedUrl = "";
    updateViewerStage();
  };
  $("btn-ab-split").onclick = () => {
    state.compareMode = state.compareMode === "ab" ? "none" : "ab";
    lastRenderedUrl = "";
    updateViewerStage();
  };

  $("btn-zoom-1to1").onclick = () => {
    state.zoom1to1 = !state.zoom1to1;
    $("canvas-wrap").classList.toggle("zoom-1to1", state.zoom1to1);
    $("btn-zoom-1to1").classList.toggle("active", state.zoom1to1);
  };

  $("caption-input").addEventListener("keydown", async (e) => {
    if (e.key === "Enter" && state.currentPhoto) {
      e.target.blur();
      await rpc.call("Metadata.setCaption", {
        photo_id: state.currentPhoto.id,
        caption: e.target.value,
      });
    }
  });

  // Copy/Paste FX + Safe Baked Save + Restore + Export
  $("btn-copy-fx").onclick = () => {
    state.clipboardOps = structuredClone(state.currentOps);
    $("btn-copy-fx").textContent = `Copied (${state.clipboardOps.length})`;
    setTimeout(() => ($("btn-copy-fx").textContent = "Copy FX"), 1200);
  };
  $("btn-paste-fx").onclick = () => {
    if (!state.clipboardOps) return alert("No effects copied yet.");
    commitOps(structuredClone(state.clipboardOps));
  };
  $("btn-save-baked").onclick = async () => {
    if (!state.currentPhoto) return;
    if (!confirm("Bake current edits into the image file?\n\nThe untouched original will be safely backed up to .photodeck-originals/ so you can restore it anytime.")) return;
    try {
      const updated = await rpc.call("Export.saveBaked", { photo_id: state.currentPhoto.id, quality: 94 });
      state.currentPhoto = updated;
      state.currentOps = [];
      lastRenderedUrl = "";
      renderStackChips();
      syncSlidersFromOps();
      updateRestoreBackupBtn();
      updateViewerStage();
    } catch (err) {
      alert(`Save failed: ${err.message}`);
    }
  };
  $("btn-restore-orig").onclick = async () => {
    if (!state.currentPhoto) return;
    if (!confirm("Restore untouched original from .photodeck-originals/?")) return;
    try {
      const updated = await rpc.call("Export.restoreOriginal", { photo_id: state.currentPhoto.id });
      state.currentPhoto = updated;
      state.currentOps = [];
      lastRenderedUrl = "";
      renderStackChips();
      syncSlidersFromOps();
      updateRestoreBackupBtn();
      updateViewerStage();
    } catch (err) {
      alert(`Restore failed: ${err.message}`);
    }
  };
  $("btn-editor-export").onclick = () => {
    if (state.currentPhoto) openExportModal([state.currentPhoto.id]);
  };

  // Video controls
  $("btn-vid-set-in").onclick = () => {
    const t = $("viewer-video").currentTime || 0;
    const cur = state.currentOps.find((o) => o.type === "video_trim");
    const end_sec = cur?.end_sec != null && cur.end_sec > t ? cur.end_sec : null;
    upsertOp("video_trim", { type: "video_trim", start_sec: t, end_sec });
  };
  $("btn-vid-set-out").onclick = () => {
    const t = $("viewer-video").currentTime || 0;
    const cur = state.currentOps.find((o) => o.type === "video_trim");
    const start_sec = cur && cur.start_sec < t ? cur.start_sec : 0;
    upsertOp("video_trim", { type: "video_trim", start_sec, end_sec: t });
  };
  $("btn-vid-reset-trim").onclick = () => upsertOp("video_trim", null, true);
  $("btn-vid-snapshot").onclick = async () => {
    if (!state.currentPhoto) return;
    const time_sec = $("viewer-video").currentTime || 0;
    try {
      const res = await rpc.call("Video.snapshot", { photo_id: state.currentPhoto.id, time_sec });
      alert(`Saved snapshot frame:\n${res.saved_path}`);
    } catch (err) {
      alert(`Snapshot failed: ${err.message}`);
    }
  };

  // Edit tabs
  for (const tabBtn of document.querySelectorAll(".edit-tab")) {
    tabBtn.onclick = () => {
      for (const b of document.querySelectorAll(".edit-tab")) b.classList.remove("active");
      tabBtn.classList.add("active");
      for (const p of document.querySelectorAll("#tab-basic, #tab-tuning, #tab-effects")) p.classList.add("hidden");
      $(`tab-${tabBtn.dataset.tab}`).classList.remove("hidden");
    };
  }

  // One-click ops
  $("op-lucky").onclick = () => toggleOneClickOp("feeling_lucky");
  $("op-autocontrast").onclick = () => toggleOneClickOp("auto_contrast");
  $("op-autocolor").onclick = () => toggleOneClickOp("auto_color");
  $("op-bw").onclick = () => toggleOneClickOp("bw");
  $("op-sepia").onclick = () => toggleOneClickOp("sepia");
  $("op-warm").onclick = () => toggleOneClickOp("warmify");
  $("op-invert").onclick = () => toggleOneClickOp("invert");

  // Crop mode
  $("btn-crop-mode").onclick = () => {
    state.cropMode = !state.cropMode;
    $("crop-overlay").classList.toggle("hidden", !state.cropMode);
    $("crop-controls").classList.toggle("hidden", !state.cropMode);
    $("btn-crop-mode").classList.toggle("active", state.cropMode);
    if (state.cropMode) {
      state.cropRect = { left: 0.1, top: 0.1, right: 0.9, bottom: 0.9 };
      const box = $("crop-box");
      box.style.left = "10%";
      box.style.top = "10%";
      box.style.width = "80%";
      box.style.height = "80%";
    }
  };
  for (const chip of document.querySelectorAll(".ratio-row .chip")) {
    chip.onclick = () => {
      for (const c of document.querySelectorAll(".ratio-row .chip")) c.classList.remove("active");
      chip.classList.add("active");
      state.cropRatio = Number(chip.dataset.ratio);
    };
  }
  $("btn-crop-cancel").onclick = () => $("btn-crop-mode").click();
  $("btn-crop-apply").onclick = () => {
    if (state.cropRect && state.cropRect.right - state.cropRect.left > 0.02 && state.cropRect.bottom - state.cropRect.top > 0.02) {
      upsertOp("crop", { type: "crop", ...state.cropRect });
    }
    $("btn-crop-mode").click();
  };

  // Sliders
  $("sl-straighten").addEventListener("input", (e) => {
    $("val-straighten").textContent = `${Number(e.target.value).toFixed(1)}°`;
  });
  $("sl-straighten").addEventListener("change", (e) => {
    const angle_deg = Number(e.target.value);
    upsertOp("straighten", { type: "straighten", angle_deg }, Math.abs(angle_deg) < 0.05);
  });

  for (const [id, valId, fmt] of [
    ["sl-fill", "val-fill", (v) => `${Math.round(v * 100)}%`],
    ["sl-highlights", "val-highlights", (v) => `${Math.round(v * 100)}%`],
    ["sl-shadows", "val-shadows", (v) => `${Math.round(v * 100)}%`],
    ["sl-temp", "val-temp", (v) => `${Math.round(v * 100)}`],
  ]) {
    $(id).addEventListener("input", (e) => {
      $(valId).textContent = fmt(Number(e.target.value));
    });
    $(id).addEventListener("change", () => readTuningFromSliders());
  }

  $("sl-sat").addEventListener("input", (e) => {
    $("val-sat").textContent = `${Math.round(Number(e.target.value) * 100)}%`;
  });
  $("sl-sat").addEventListener("change", (e) => {
    const amount = Number(e.target.value);
    upsertOp("saturation", { type: "saturation", amount }, Math.abs(amount) < 0.01);
  });

  $("sl-sharpen").addEventListener("input", (e) => {
    $("val-sharpen").textContent = Number(e.target.value).toFixed(1);
  });
  $("sl-sharpen").addEventListener("change", (e) => {
    const amount = Number(e.target.value);
    upsertOp("sharpen", { type: "sharpen", amount }, amount < 0.05);
  });

  $("sl-vignette").addEventListener("input", (e) => {
    $("val-vignette").textContent = `${Math.round(Number(e.target.value) * 100)}%`;
  });
  $("sl-vignette").addEventListener("change", (e) => {
    const strength = Number(e.target.value);
    upsertOp("vignette", { type: "vignette", strength, radius: 0.65 }, strength < 0.02);
  });

  // Undo / Redo / Revert
  $("btn-undo").onclick = () => {
    if (!state.undoStack.length) return;
    state.redoStack.push(structuredClone(state.currentOps));
    commitOps(state.undoStack.pop(), false);
  };
  $("btn-redo").onclick = () => {
    if (!state.redoStack.length) return;
    state.undoStack.push(structuredClone(state.currentOps));
    commitOps(state.redoStack.pop(), false);
  };
  $("btn-revert").onclick = async () => {
    if (!state.currentPhoto) return;
    state.undoStack.push(structuredClone(state.currentOps));
    state.redoStack = [];
    const updated = await rpc.call("Edit.revert", { photo_id: state.currentPhoto.id });
    state.currentPhoto = updated;
    state.currentOps = [];
    lastRenderedUrl = "";
    renderStackChips();
    syncSlidersFromOps();
    updateViewerStage();
  };

  // Global keyboard shortcuts
  document.addEventListener("keydown", (e) => {
    if (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA" || e.target.tagName === "SELECT") return;
    if (e.ctrlKey && e.key.toLowerCase() === "f") {
      e.preventDefault();
      $("search-input").focus();
      return;
    }
    if (e.ctrlKey && e.key.toLowerCase() === "h") {
      e.preventDefault();
      const targetId = state.mode === "editor" ? state.currentPhoto?.id : state.selectedId;
      if (targetId) toggleHold(targetId);
      return;
    }
    if (state.mode === "library") {
      if (e.key === "Enter" && state.selectedId) openEditor(state.selectedId);
      return;
    }
    if (e.key === "Escape") closeEditor();
    else if (e.key === "ArrowLeft") navigatePhoto(-1);
    else if (e.key === "ArrowRight") navigatePhoto(1);
    else if (e.key === " ") {
      e.preventDefault();
      state.compareMode = state.compareMode === "original" ? "none" : "original";
      lastRenderedUrl = "";
      updateViewerStage();
    } else if (e.key.toLowerCase() === "s" && !e.ctrlKey) {
      $("btn-star").click();
    } else if (e.ctrlKey && e.key.toLowerCase() === "r") {
      e.preventDefault();
      rotatePhoto(e.shiftKey ? 3 : 1);
    } else if (e.ctrlKey && e.key.toLowerCase() === "z") {
      e.preventDefault();
      $("btn-undo").click();
    } else if (e.ctrlKey && e.key.toLowerCase() === "y") {
      e.preventDefault();
      $("btn-redo").click();
    }
  });
}

function formatBytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(2)} MB`;
}

function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

wireUI();
