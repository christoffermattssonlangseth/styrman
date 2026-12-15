// Team page: every deck from the owner's chosen sources, grouped. Pick your
// name, then open a deck to label it; progress shown is your own.
(function () {
  "use strict";

  var m = location.pathname.match(/^\/s\/([A-Za-z0-9_-]{16,})\/?$/);
  var base = m ? "/s/" + m[1] : null;
  var NAME_KEY = "styrman-deck-name";
  var $ = function (id) { return document.getElementById(id); };
  var page = null;

  function show(view) {
    ["name-view", "list-view", "error-view"].forEach(function (v) { $(v).hidden = v !== view; });
  }
  function fail(text) {
    if (text) $("error-text").textContent = text;
    show("error-view");
  }
  // The page's theme carries over to the decks opened from it.
  var THEME_KEY = "styrman-board-theme";
  function setTheme(t) {
    if (t === "haga") document.documentElement.setAttribute("data-theme", "haga");
    try { if (t) localStorage.setItem(THEME_KEY, t); else localStorage.removeItem(THEME_KEY); } catch (e) { /* private mode */ }
  }
  function readName() { try { return localStorage.getItem(NAME_KEY); } catch (e) { return null; } }
  function saveName(v) { try { localStorage.setItem(NAME_KEY, v); } catch (e) { /* private mode */ } }

  function getBoard(who) {
    var url = base + "/board" + (who ? "?name=" + encodeURIComponent(who) : "");
    return fetch(url, { credentials: "omit", cache: "no-store" }).then(function (r) {
      if (r.status === 404) throw Object.assign(new Error("gone"), { gone: true });
      if (r.status === 400) throw Object.assign(new Error("bad name"), { badName: true });
      if (r.status === 429) throw new Error("Too many requests. Reload in a minute.");
      if (!r.ok) throw new Error("The decks couldn't be loaded (" + r.status + ").");
      return r.json();
    });
  }

  function listed(who) {
    var list = (page && page.reviewers) || [];
    var w = (who || "").toLowerCase();
    for (var i = 0; i < list.length; i++) if (list[i].toLowerCase() === w) return list[i];
    return who;
  }

  // Always start by asking who's labelling (a shared device must not carry on
  // as the last person); the last name used here is outlined.
  function askName() {
    var list = page.reviewers || [];
    var box = $("name-list");
    box.textContent = "";
    box.hidden = !list.length;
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
    $("name-input").value = last && list.indexOf(last) < 0 ? last : "";
    $("name-error").hidden = true;
    show("name-view");
  }

  var loads = 0;
  function begin(who) {
    var gen = ++loads;
    getBoard(who).then(function (p) {
      if (gen !== loads) return;
      saveName(who);
      $("who").textContent = who;
      render(p, who);
    }).catch(function (e) {
      if (gen !== loads) return;
      if (e.gone) return fail();
      if (e.badName) {
        askName();
        $("name-error").hidden = false;
        return;
      }
      fail(e.message || "No connection. Reload to try again.");
    });
  }


  // Sections fold (closed at first); a big section is split by the first part
  // of each deck's title (marker or channel). What's open is kept while you
  // go into a deck and back.
  var OPEN_KEY = "styrman-board-open";
  function openSet() {
    try { return JSON.parse(sessionStorage.getItem(OPEN_KEY) || "[]"); } catch (e) { return []; }
  }
  function remember(key, open) {
    var s = openSet().filter(function (k) { return k !== key; });
    if (open) s.push(key);
    try { sessionStorage.setItem(OPEN_KEY, JSON.stringify(s)); } catch (e) { /* private mode */ }
  }
  function progress(decks) {
    var a = 0, t = 0, done = 0;
    decks.forEach(function (d) {
      a += Math.min(d.answered, d.total); t += d.total;
      if (d.total && d.answered >= d.total) done++;
    });
    return { answered: a, total: t, done: done, count: decks.length };
  }
  function fold(key, title, decks, level) {
    var det = document.createElement("details");
    det.className = "fold fold-" + level;
    det.open = openSet().indexOf(key) >= 0;
    det.addEventListener("toggle", function () { remember(key, det.open); });
    var sum = document.createElement("summary");
    var t = document.createElement("span");
    t.className = "fold-title";
    t.textContent = title;
    var pr = progress(decks);
    var c = document.createElement("span");
    var all = pr.count && pr.done === pr.count;
    c.className = "deck-count" + (all ? " done" : "");
    c.textContent = pr.count + (pr.count === 1 ? " deck" : " decks") + " · " +
      (all ? "✓ all done" : pr.done + " done");
    sum.appendChild(t);
    sum.appendChild(c);
    det.appendChild(sum);
    return det;
  }
  function deckList(decks, who) {
    var ul = document.createElement("ul");
    ul.className = "decks";
    decks.forEach(function (d) {
      var li = document.createElement("li");
      var a = document.createElement("a");
      a.href = base + "/d/" + encodeURIComponent(d.id) + "#name=" + encodeURIComponent(who);
      var t = document.createElement("span");
      t.className = "deck-title";
      t.textContent = d.title;
      var c = document.createElement("span");
      var done = !d.unavailable && d.total && d.answered >= d.total;
      c.className = "deck-count" + (done ? " done" : "");
      c.textContent = d.unavailable ? "– / " + d.total : done ? "✓ " + d.total : d.answered + " / " + d.total;
      if (d.unavailable) c.title = "Can't be read right now";
      a.appendChild(t);
      a.appendChild(c);
      li.appendChild(a);
      ul.appendChild(li);
    });
    return ul;
  }

  function render(p, who) {
    var box = $("groups");
    box.textContent = "";
    p.groups.forEach(function (g) {
      var sec = fold(g.label, g.label, g.decks, 1);
      if (!g.decks.length) {
        var none = document.createElement("p");
        none.className = "muted";
        none.textContent = "No decks yet.";
        sec.appendChild(none);
      } else if (g.decks.length <= 6) {
        sec.appendChild(deckList(g.decks, who));
      } else {
        var order = [], by = Object.create(null);
        g.decks.forEach(function (d) {
          var k = d.title.split(" · ")[0];
          if (!by[k]) { by[k] = []; order.push(k); }
          by[k].push(d);
        });
        order.forEach(function (k) {
          var sub = fold(g.label + "/" + k, k, by[k], 2);
          sub.appendChild(deckList(by[k], who));
          sec.appendChild(sub);
        });
      }
      box.appendChild(sec);
    });
    show("list-view");
  }

  function load() {
    if (!base) return fail();
    getBoard(null).then(function (p) {
      page = p;
      document.title = p.title;
      setTheme(p.theme);
      $("title").textContent = p.title;
      var n = 0;
      p.groups.forEach(function (g) { n += g.decks.length; });
      $("sub").textContent = n + (n === 1 ? " deck" : " decks");
      askName();
    }).catch(function (e) {
      if (e.gone) return fail();
      fail(e.message || "No connection. Reload to try again.");
    });
  }

  $("name-form").addEventListener("submit", function (e) {
    e.preventDefault();
    var v = $("name-input").value.trim();
    if (v) begin(v);
  });
  $("btn-name").addEventListener("click", askName);
  load();
})();
