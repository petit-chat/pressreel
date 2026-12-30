// The review page: the DOM around logic.js. Two modes, chosen alone:
// local (served by `pressreel review`: the inbox, decisions saved as you
// go) and file (GitHub Pages or the file itself: open a batch or a list,
// progress in localStorage, export at any time).
'use strict';
(function () {
  const P = globalThis.Pressreel;
  const $ = (id) => document.getElementById(id);
  const video = $('video');
  const next = $('next');

  let mode = 'file';
  let items = [];
  let byId = new Map();
  let session = null;
  let key = '';
  let fileName = '';

  const toast = (text) => { $('toast').textContent = text; };
  const now = () => new Date().toISOString().replace(/\.\d{3}Z$/, 'Z');

  function save() {
    try { localStorage.setItem(key, JSON.stringify(session)); } catch { /* private mode: no progress kept */ }
  }

  function load(k) {
    try { return JSON.parse(localStorage.getItem(k) || 'null'); } catch { return null; }
  }

  // --- Showing a video -----------------------------------------------------

  // Browsers reset the speed when a source loads, so set it each time.
  function fast() { video.defaultPlaybackRate = 2; video.playbackRate = 2; }
  video.addEventListener('loadedmetadata', fast);

  // The original address first; if the browser cannot play it (the blog
  // refuses other sites, for example) the local server passes it through.
  video.addEventListener('error', () => {
    const id = P.current(session);
    const item = byId.get(id);
    const proxy = item && `video/${encodeURIComponent(item.batch)}/${encodeURIComponent(id)}`;
    if (mode === 'local' && item && !video.src.endsWith(proxy)) {
      video.src = proxy;
      video.play().catch(() => {});
    } else {
      $('fail').hidden = false;
    }
  });

  function show() {
    const id = P.current(session);
    const n = P.left(session);
    $('count').textContent = n ? `${n} left` : '';
    $('player').hidden = !id;
    $('done').hidden = Boolean(id);
    if (!id) {
      video.removeAttribute('src');
      video.load();
      $('done-text').textContent = mode === 'local'
        ? 'Every video is decided. The decisions and kept.txt are in ~/.pressreel/done/.'
        : 'Every video is decided. Download kept.txt and the decisions below.';
      return;
    }
    const item = byId.get(id);
    $('fail').hidden = true;
    const link = P.safeLink(item.video_url);
    $('fail-link').href = link || '#';
    video.src = link || '';
    fast();
    video.play().catch(() => {});
    const following = byId.get(P.upcoming(session));
    if (following && P.safeLink(following.video_url)) next.src = following.video_url;

    const post = P.safeLink(item.post_url);
    $('post').textContent = item.post_title || item.post_url || item.video_url;
    $('post').href = post || link || '#';
    const meta = [];
    if (item.published) meta.push(item.published.slice(0, 10));
    if (item.format) meta.push(item.format);
    if (item.size) meta.push(`${(item.size / 1e6).toFixed(1)} MB`);
    if (item.found_by && item.found_by.source) meta.push(`found by ${item.found_by.source}`);
    $('meta').textContent = meta.length ? `· ${meta.join(' · ')}` : '';
  }

  // --- Deciding ------------------------------------------------------------

  async function post(id, decision) {
    if (mode !== 'local') return true;
    const item = byId.get(id);
    try {
      const r = await fetch('api/decisions', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ batch: item.batch, id, decision }),
      });
      if (!r.ok) throw new Error(await r.text());
      return true;
    } catch (e) {
      toast(`Not saved: ${e.message}. Try again.`);
      return false;
    }
  }

  let busy = false;
  async function act(what) {
    if (!session || busy) return;
    busy = true;
    try {
      if (what === 'keep' || what === 'reject') {
        const id = P.current(session);
        if (!id) return;
        if (!(await post(id, what))) return;
        session = P.decide(session, what, now());
        toast(`${what === 'keep' ? 'Kept' : 'Rejected'}. Z to undo.`);
      } else if (what === 'later') {
        session = P.later(session);
        toast('Moved to the end.');
      } else if (what === 'undo') {
        const { session: back, undone } = P.undo(session);
        if (back === session) { toast('Nothing to undo.'); return; }
        if (undone && !(await post(undone, null))) return;
        session = back;
        toast('Undone.');
      }
      save();
      show();
    } finally {
      busy = false;
    }
  }

  function pause() {
    if (video.paused) video.play().catch(() => {}); else video.pause();
    $('pause').firstChild.textContent = video.paused ? 'Play ' : 'Pause ';
  }

  for (const id of ['keep', 'reject', 'later', 'undo']) $(id).addEventListener('click', () => act(id));
  $('pause').addEventListener('click', pause);

  document.addEventListener('keydown', (e) => {
    if (e.metaKey || e.ctrlKey || e.altKey || e.repeat || !session) return;
    if (e.target instanceof HTMLInputElement) return;
    const keys = { ArrowRight: 'keep', ArrowLeft: 'reject', ArrowDown: 'later', z: 'undo', Z: 'undo' };
    if (keys[e.key]) {
      e.preventDefault();
      act(keys[e.key]);
    } else if (e.key === ' ' && !(e.target instanceof HTMLButtonElement)) {
      e.preventDefault();
      pause();
    }
  });

  // Swipe: right keeps, left rejects, down is later.
  let touch = null;
  $('stage').addEventListener('touchstart', (e) => {
    touch = { x: e.touches[0].clientX, y: e.touches[0].clientY };
  }, { passive: true });
  $('stage').addEventListener('touchend', (e) => {
    if (!touch) return;
    const dx = e.changedTouches[0].clientX - touch.x;
    const dy = e.changedTouches[0].clientY - touch.y;
    touch = null;
    if (Math.abs(dx) > 80 && Math.abs(dx) > Math.abs(dy)) act(dx > 0 ? 'keep' : 'reject');
    else if (dy > 80) act('later');
  });

  // --- File mode -----------------------------------------------------------

  async function openFile(file) {
    const { items: list, errors } = await P.parse(await file.text());
    $('errors').textContent = errors.length
      ? `${errors.length} line(s) skipped:\n${errors.slice(0, 5).join('\n')}`
      : '';
    if (!list.length) { toast(`No video in ${file.name}.`); return; }
    fileName = file.name;
    const k = P.storageKey(file.name, list);
    begin(list, k, load(k), file.name);
    $('open').hidden = true;
    $('exports').hidden = false;
  }

  // `saved`: where this browser stopped (order, undo) and the decisions.
  function begin(list, storage, saved, where) {
    items = list;
    byId = new Map(items.map((i) => [i.id, i]));
    key = storage;
    session = P.start(items, saved);
    $('where').textContent = where;
    save();
    show();
  }

  function download(name, text) {
    const a = document.createElement('a');
    a.href = URL.createObjectURL(new Blob([text], { type: 'text/plain' }));
    a.download = name;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  }

  const stem = () => fileName.replace(/\.(jsonl|json|txt)$/i, '');
  $('export-kept').addEventListener('click', () => download(`${stem()}.kept.txt`, P.exportKept(session, items)));
  $('export-decisions').addEventListener('click', () =>
    download(`${stem()}.decisions.jsonl`, P.exportDecisions(session, items)));
  $('other').addEventListener('click', () => {
    $('player').hidden = $('done').hidden = $('exports').hidden = true;
    $('open').hidden = false;
    $('count').textContent = '';
    video.pause();
    $('file').value = '';
    $('file').focus();
  });
  $('file').addEventListener('change', (e) => { if (e.target.files[0]) openFile(e.target.files[0]); });
  const drop = $('drop');
  drop.addEventListener('dragover', (e) => { e.preventDefault(); drop.classList.add('over'); });
  drop.addEventListener('dragleave', () => drop.classList.remove('over'));
  drop.addEventListener('drop', (e) => {
    e.preventDefault();
    drop.classList.remove('over');
    if (e.dataTransfer.files[0]) openFile(e.dataTransfer.files[0]);
  });

  // --- Local mode ----------------------------------------------------------

  // Every batch of the inbox, newest first, with what is already decided.
  async function local() {
    if (!location.protocol.startsWith('http')) return false;
    let batches;
    try {
      const r = await fetch('api/batches');
      if (!r.ok) return false;
      batches = await r.json();
    } catch {
      return false;
    }
    mode = 'local';
    const list = [];
    const decisions = {};
    for (const b of batches) {
      const r = await fetch(`api/batches/${encodeURIComponent(b.name)}`);
      if (!r.ok) continue;
      const data = await r.json();
      for (const line of data.lines) list.push({ ...line, batch: b.name });
      Object.assign(decisions, data.decisions);
    }
    // The server's decisions win; this browser only keeps the order and undo.
    const saved = { ...load('pressreel:local'), decisions };
    begin(list, 'pressreel:local', saved, `${batches.length} batch${batches.length === 1 ? '' : 'es'} in the inbox`);
    return true;
  }

  local().then((ok) => {
    if (!ok) $('open').hidden = false;
  });
})();
