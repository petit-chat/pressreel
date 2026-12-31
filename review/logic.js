// The review page's pure logic: reading a batch or a plain list of video
// addresses, the queue, decisions, "later", undo and export. No DOM and no
// network, so `node --test review/logic.test.mjs` tests it. A classic script (not a
// module) so the page also works opened as a file, where browsers refuse
// to import modules.
(function (root) {
  'use strict';

  const WEB = /^https?:\/\/\S+$/i;

  // First 16 hex digits of the SHA-256 of the address: the same id as the
  // scanner's, so a plain list and a batch agree.
  async function idOf(url) {
    const d = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(url));
    return [...new Uint8Array(d)].slice(0, 8).map((b) => b.toString(16).padStart(2, '0')).join('');
  }

  // A batch (one JSON object per line) or a plain list (one address per
  // line, petit-tri's format). A bad line is reported with its number and
  // skipped, never fatal. The same video twice is kept once.
  async function parse(text) {
    const items = [];
    const errors = [];
    const seen = new Set();
    const lines = text.split(/\r?\n/);
    for (let i = 0; i < lines.length; i++) {
      const raw = lines[i].trim();
      if (!raw || raw.startsWith('#')) continue;
      let item;
      if (raw.startsWith('{')) {
        try {
          item = JSON.parse(raw);
        } catch {
          errors.push(`line ${i + 1}: not valid JSON`);
          continue;
        }
        if (typeof item.video_url !== 'string' || !WEB.test(item.video_url)) {
          errors.push(`line ${i + 1}: no video_url`);
          continue;
        }
      } else if (WEB.test(raw)) {
        item = { video_url: raw };
      } else {
        errors.push(`line ${i + 1}: not a web address`);
        continue;
      }
      if (typeof item.id !== 'string' || !item.id) item.id = await idOf(item.video_url);
      if (seen.has(item.id)) continue;
      seen.add(item.id);
      items.push(item);
    }
    return { items, errors };
  }

  // A session: the videos still to decide (`order`, the current one first),
  // the decisions, and what to undo. Plain JSON, so it is saved as it is.
  // `saved` (a session from localStorage or the server's decisions) keeps
  // its order; new videos join at the end.
  function start(items, saved) {
    const decisions = { ...(saved && saved.decisions) };
    const ids = new Set(items.map((i) => i.id));
    const open = (id) => ids.has(id) && !decisions[id];
    let order = (saved && Array.isArray(saved.order) ? saved.order : []).filter(open);
    const placed = new Set(order);
    const fresh = items.filter((i) => open(i.id) && !placed.has(i.id));
    order = order.concat(fresh.map((i) => i.id));
    for (const id of Object.keys(decisions)) if (!ids.has(id)) delete decisions[id];
    const history = (saved && Array.isArray(saved.history) ? saved.history : [])
      .filter((h) => ids.has(h.id));
    return { order, decisions, history };
  }

  const current = (s) => s.order[0];
  const upcoming = (s) => s.order[1];
  const left = (s) => s.order.length;

  // keep or reject the current video.
  function decide(s, decision, at) {
    const id = current(s);
    if (!id || (decision !== 'keep' && decision !== 'reject')) return s;
    return {
      order: s.order.slice(1),
      decisions: { ...s.decisions, [id]: { decision, at } },
      history: [...s.history, { id, kind: decision }],
    };
  }

  // The current video to the end of the queue.
  function later(s) {
    const id = current(s);
    if (!id || s.order.length < 2) return s;
    return { ...s, order: [...s.order.slice(1), id], history: [...s.history, { id, kind: 'later' }] };
  }

  // Undoes the last keep, reject or later: that video is current again.
  // Returns the session and the id whose decision was taken back, if any.
  function undo(s) {
    const last = s.history[s.history.length - 1];
    if (!last) return { session: s, undone: null };
    const order = [last.id, ...s.order.filter((id) => id !== last.id)];
    const decisions = { ...s.decisions };
    const undone = last.kind === 'later' ? null : last.id;
    if (undone) delete decisions[undone];
    return { session: { order, decisions, history: s.history.slice(0, -1) }, undone };
  }

  // The decisions file: one line per decided video, in the batch's order.
  function exportDecisions(s, items) {
    return items
      .filter((i) => s.decisions[i.id])
      .map((i) => JSON.stringify({
        id: i.id, video_url: i.video_url, decision: s.decisions[i.id].decision, at: s.decisions[i.id].at,
      }) + '\n')
      .join('');
  }

  // kept.txt: one address per line, for aria2c -i or wget -i.
  function exportKept(s, items) {
    return items
      .filter((i) => s.decisions[i.id] && s.decisions[i.id].decision === 'keep')
      .map((i) => i.video_url + '\n')
      .join('');
  }

  // Where a file's progress is kept in the browser: its name and content.
  function storageKey(name, items) {
    return `pressreel:${name}:${items.length}:${items.length ? items[0].id : ''}`;
  }

  // Only web addresses become links: a batch is data, never code.
  const safeLink = (u) => (typeof u === 'string' && WEB.test(u) ? u : null);

  root.Pressreel = {
    idOf, parse, start, current, upcoming, left, decide, later, undo,
    exportDecisions, exportKept, storageKey, safeLink,
  };
})(globalThis);
