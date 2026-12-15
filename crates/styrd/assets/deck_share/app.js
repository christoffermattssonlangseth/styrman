// Shared card deck: swipe or tap to label each card. Answers go to the
// owner's Mac; nothing is kept here except the name you typed.
(function () {
  "use strict";

  // A deck link (/s/{token}) or a deck on a team page (/s/{token}/d/{deck}).
  var m = location.pathname.match(/^\/s\/([A-Za-z0-9_-]{16,})(\/d\/([A-Za-z0-9]+))?\/?$/);
  var token = m ? m[1] : null;
  var base = token ? "/s/" + token + (m[2] || "") : null;
  var board = token && m[2] ? "/s/" + token : null;
  // A deck opened from a team page takes that page's theme.
  if (board) {
    try {
      if (localStorage.getItem("styrman-board-theme") === "haga") document.documentElement.setAttribute("data-theme", "haga");
    } catch (e) { /* private mode */ }
  }
  // Opened from the team page, which already asked for the name.
  var handed = null;
  var hm = board && location.hash.match(/^#name=(.+)$/);
  if (hm) {
    try { handed = decodeURIComponent(hm[1]); } catch (e) { handed = null; }
    window.history.replaceState(null, "", location.pathname);
  }
  var NAME_KEY = "styrman-deck-name";

  var $ = function (id) { return document.getElementById(id); };
  var deck = null;          // {title, source, labels, state, answered, total, items}
  var name = null;
  var current = -1;         // index into deck.items
  var undoStack = [];       // [{n, previous}] for undo
  var loads = 0;            // the latest name load; older replies are dropped
  var posting = 0;          // answers being written
  var showCtx = false;
  var busy = false;
  var reviewing = false;    // walking every card after finishing

  function show(view) {
    ["name-view", "card-view", "done-view", "error-view"].forEach(function (v) {
      $(v).hidden = v !== view;
    });
  }

  function toast(text) {
    var t = $("toast");
    t.textContent = text;
    t.hidden = false;
    clearTimeout(toast.timer);
    toast.timer = setTimeout(function () { t.hidden = true; }, 2600);
  }

  function fail(text) {
    if (text) $("error-text").textContent = text;
    show("error-view");
  }

  function readName() {
    try { return localStorage.getItem(NAME_KEY); } catch (e) { return null; }
  }
  function saveName(v) {
    try { localStorage.setItem(NAME_KEY, v); } catch (e) { /* private mode */ }
  }

  function labelFor(dir) { return deck.labels[dir]; }

  function updateHeader() {
    $("title").textContent = deck.title || "Card deck";
    document.title = deck.title || "Card deck";
    $("sub").textContent = deck.source ? "From " + deck.source : "";
    $("count").textContent = deck.answered + " / " + deck.total;
    var pct = deck.total ? Math.round(100 * deck.answered / deck.total) : 0;
    $("progress-fill").style.width = pct + "%";
  }

  function isOpen(it) { return it.label == null || it.label === "unset"; }

  function nextIndex(from) {
    var items = deck.items;
    if (reviewing) return from + 1 < items.length ? from + 1 : -1;
    for (var i = from + 1; i < items.length; i++) if (isOpen(items[i])) return i;
    for (var j = 0; j <= from && j < items.length; j++) if (isOpen(items[j])) return j;
    return -1;
  }

  function preload(i) {
    if (i < 0 || i >= deck.items.length) return;
    var img = new Image();
    img.src = base + "/items/" + deck.items[i].n + "/image";
  }

  function render() {
    updateHeader();
    if (current < 0) {
      reviewing = false;
      $("btn-undo-done").hidden = undoStack.length === 0;
      show("done-view");
      return;
    }
    show("card-view");
    var it = deck.items[current];
    var card = $("card");
    card.style.transform = "";
    card.style.opacity = "";
    setHints(0, 0);
    $("img").src = base + "/items/" + it.n + "/image";
    $("btn-ctx").hidden = !it.has_context;
    showCtx = showCtx && it.has_context;
    var ctx = $("ctx");
    if (it.has_context) ctx.src = base + "/items/" + it.n + "/image?context=1";
    ctx.hidden = !showCtx;
    $("btn-ctx").textContent = showCtx ? "Hide context" : "Show context";
    var cap = $("caption");
    cap.textContent = it.caption || "";
    if (!isOpen(it)) {
      var was = document.createElement("span");
      was.className = "was";
      was.textContent = (it.caption ? " · " : "") + "answered: " + it.label;
      cap.appendChild(was);
    }
    $("btn-undo").disabled = undoStack.length === 0 || busy;
    preload(nextIndex(current));
  }

  function setHints(dx, dy) {
    var r = Math.max(0, Math.min(1, dx / 90));
    var l = Math.max(0, Math.min(1, -dx / 90));
    var u = deck.labels.up ? Math.max(0, Math.min(1, -dy / 90)) : 0;
    if (u > Math.max(r, l)) { r = 0; l = 0; } else { u = 0; }
    $("hint-right").style.opacity = r;
    $("hint-left").style.opacity = l;
    $("hint-up").style.opacity = u;
  }

  function post(path, body) {
    posting++;
    var done = function () { posting--; };
    var req = fetch(base + path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      credentials: "omit",
      cache: "no-store"
    }).then(function (r) {
      if (r.status === 404) { var e = new Error("gone"); e.gone = true; throw e; }
      if (r.status === 429) throw new Error("Too many requests. Wait a moment and try again.");
      if (!r.ok) throw new Error("The answer wasn't saved (" + r.status + ").");
      return r.json();
    });
    req.then(done, done);
    return req;
  }

  function applyProgress(p) {
    deck.answered = p.answered;
    deck.total = p.total;
    deck.state = p.state;
  }

  function answer(dir) {
    if (busy || current < 0) return;
    var label = labelFor(dir);
    if (!label) return;
    var it = deck.items[current];
    busy = true;
    var card = $("card");
    var off = dir === "up" ? "translate(0, -120%)" :
      "translate(" + (dir === "right" ? 140 : -140) + "%, 0) rotate(" + (dir === "right" ? 18 : -18) + "deg)";
    card.style.transform = off;
    card.style.opacity = "0";
    post("/answers", { id: it.id, label: label, name: name }).then(function (p) {
      undoStack.push({ n: current, previous: it.label == null ? "unset" : it.label });
      it.label = label;
      applyProgress(p);
      current = nextIndex(current);
      // Stay locked until the next card is on screen, so a fast second tap
      // can't answer a card nobody has seen.
      setTimeout(function () { busy = false; render(); }, 120);
    }).catch(function (e) {
      busy = false;
      if (e.gone) return fail();
      card.style.transform = "";
      card.style.opacity = "";
      setHints(0, 0);
      toast(e.message || "No connection. Try again.");
    });
  }

  function undo() {
    if (busy || undoStack.length === 0) return;
    var h = undoStack[undoStack.length - 1];
    var it = deck.items[h.n];
    busy = true;
    post("/answers", { id: it.id, label: h.previous, name: name }).then(function (p) {
      undoStack.pop();
      it.label = h.previous === "unset" ? null : h.previous;
      applyProgress(p);
      busy = false;
      current = h.n;
      render();
    }).catch(function (e) {
      busy = false;
      if (e.gone) return fail();
      toast(e.message || "No connection. Try again.");
    });
  }

  function toggleCtx() {
    if (current < 0 || !deck.items[current].has_context) return;
    showCtx = !showCtx;
    $("ctx").hidden = !showCtx;
    $("btn-ctx").textContent = showCtx ? "Hide context" : "Show context";
  }

  // Swipe with pointer events (touch, pen, mouse).
  function setupDrag() {
    var card = $("card");
    var start = null;
    card.addEventListener("pointerdown", function (e) {
      if (busy || e.button > 0) return;
      start = { x: e.clientX, y: e.clientY, id: e.pointerId };
      card.setPointerCapture(e.pointerId);
      card.classList.add("dragging");
    });
    card.addEventListener("pointermove", function (e) {
      if (!start || e.pointerId !== start.id) return;
      var dx = e.clientX - start.x, dy = e.clientY - start.y;
      card.style.transform = "translate(" + dx + "px," + dy + "px) rotate(" + (dx / 20) + "deg)";
      setHints(dx, dy);
    });
    function end(e) {
      if (!start || e.pointerId !== start.id) return;
      var dx = e.clientX - start.x, dy = e.clientY - start.y;
      start = null;
      card.classList.remove("dragging");
      var w = card.offsetWidth || 300;
      var th = Math.max(70, w * 0.25);
      if (e.type === "pointerup") {
        if (deck.labels.up && -dy > th && Math.abs(dy) > Math.abs(dx)) return answer("up");
        if (dx > th) return answer("right");
        if (dx < -th) return answer("left");
        if (Math.abs(dx) < 6 && Math.abs(dy) < 6) toggleCtx();
      }
      card.style.transform = "";
      setHints(0, 0);
    }
    card.addEventListener("pointerup", end);
    card.addEventListener("pointercancel", end);
  }

  function setupControls() {
    $("btn-left").addEventListener("click", function () { answer("left"); });
    $("btn-right").addEventListener("click", function () { answer("right"); });
    $("btn-up").addEventListener("click", function () { answer("up"); });
    $("btn-undo").addEventListener("click", undo);
    $("btn-ctx").addEventListener("click", toggleCtx);
    $("btn-review").addEventListener("click", function () {
      reviewing = true;
      current = deck.items.length ? 0 : -1;
      render();
    });
    document.addEventListener("keydown", function (e) {
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (e.target && e.target.tagName === "INPUT") return;
      var k = e.key;
      if ($("card-view").hidden) {
        // On "All done", Z still undoes the last answer.
        if (!$("done-view").hidden && (k === "z" || k === "Z")) { e.preventDefault(); undo(); }
        return;
      }
      if (k === "ArrowRight") { e.preventDefault(); answer("right"); }
      else if (k === "ArrowLeft") { e.preventDefault(); answer("left"); }
      else if (k === "ArrowUp" && deck.labels.up) { e.preventDefault(); answer("up"); }
      else if (k === "z" || k === "Z" || k === "Backspace") { e.preventDefault(); undo(); }
      else if (k === "c" || k === "C") { toggleCtx(); }
    });
    $("name-form").addEventListener("submit", function (e) {
      e.preventDefault();
      var v = $("name-input").value.replace(/[\u0000-\u001f\u007f]/g, "").trim().slice(0, 40);
      if (!v) return;
      begin(v);
    });
    $("btn-name").addEventListener("click", askName);
    $("btn-name-done").addEventListener("click", askName);
    $("btn-undo-done").addEventListener("click", undo);
  }

  function start() {
    current = nextIndex(-1);
    render();
  }

  function getDeck(who) {
    var url = base + "/deck" + (who ? "?name=" + encodeURIComponent(who) : "");
    return fetch(url, { credentials: "omit", cache: "no-store" }).then(function (r) {
      if (r.status === 404) throw Object.assign(new Error("gone"), { gone: true });
      if (r.status === 400) throw Object.assign(new Error("bad name"), { badName: true });
      if (r.status === 429) throw new Error("Too many requests. Reload in a minute.");
      if (r.status === 503) throw new Error("The deck's files can't be read right now. Try again in a minute.");
      if (!r.ok) throw new Error("The deck couldn't be loaded (" + r.status + ").");
      return r.json();
    });
  }

  // Everyone labels every card: load this person's own answers and progress.
  function begin(who) {
    if (posting) return toast("Saving your last answer… try again in a moment.");
    var gen = ++loads;
    busy = true;
    getDeck(who).then(function (d) {
      if (gen !== loads) return;
      busy = false;
      name = who;
      saveName(who);
      $("who").textContent = who;
      $("who-done").textContent = who;
      undoStack = [];
      reviewing = false;
      deck.items = d.items || [];
      deck.answered = d.answered;
      deck.total = d.total;
      start();
    }).catch(function (e) {
      if (gen !== loads) return;
      busy = false;
      if (e.gone) return fail();
      if (e.badName) {
        askName();
        return toast("That name can't be used. Use 1–40 letters.");
      }
      fail(e.message || "No connection. Reload to try again.");
    });
  }


  // A listed name comes back spelled as listed; anyone may also type their own.
  function listed(who) {
    var list = (deck && deck.reviewers) || [];
    var w = (who || "").toLowerCase();
    for (var i = 0; i < list.length; i++) if (list[i].toLowerCase() === w) return list[i];
    return who;
  }

  function askName() {
    var list = (deck && deck.reviewers) || [];
    var box = $("name-list");
    box.textContent = "";
    box.hidden = !list.length;
    $("name-form").hidden = false;
    $("name-input").placeholder = list.length ? "Someone else? Your name" : "Your name";
    var last = listed(readName());
    list.forEach(function (n) {
      var b = document.createElement("button");
      b.type = "button";
      b.textContent = n;
      if (last && n === last) b.className = "last";
      b.addEventListener("click", function () { begin(n); });
      box.appendChild(b);
    });
    show("name-view");
    // The name used last on this device, offered but not chosen.
    var typed = last && list.indexOf(last) < 0 ? last : "";
    $("name-input").value = list.length ? typed : name || last || "";
    if (!list.length) $("name-input").focus();
  }

  function load() {
    if (!base) return fail();
    getDeck(null).then(function (d) {
      deck = d;
      deck.items = deck.items || [];
      // Pictor's decks (Point and Panorama) use HagaViewer's look.
      if (/^Pictor\b/.test(d.source || "")) document.documentElement.setAttribute("data-theme", "haga");
      $("btn-left").textContent = "← " + d.labels.left;
      $("btn-right").textContent = d.labels.right + " →";
      $("hint-left").textContent = d.labels.left;
      $("hint-right").textContent = d.labels.right;
      if (d.labels.up) {
        $("btn-up").hidden = false;
        $("btn-up").textContent = "↑ " + d.labels.up;
        $("hint-up").textContent = d.labels.up;
      }
      updateHeader();
      if (d.state === "cancelled" || d.state === "expired") return fail("This deck is closed.");
      if (board) {
        $("back").href = board;
        $("back").hidden = false;
      }
      // Always start by asking who's labelling: one link serves several people,
      // and a shared phone or computer must not continue as the last person.
      // Picking a name picks up that person's own answers where they stopped.
      // (From the team page the name was just picked there.)
      if (handed) {
        return begin(listed(handed));
      }
      askName();
    }).catch(function (e) {
      if (e.gone) return fail();
      fail(e.message || "No connection. Reload to try again.");
    });
  }

  setupDrag();
  setupControls();
  load();
})();
