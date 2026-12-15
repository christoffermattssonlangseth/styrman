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
    show("name-view");
  }

  function begin(who) {
    who = listed(who);
    saveName(who);
    $("who").textContent = who;
    getBoard(who).then(function (p) { render(p, who); }).catch(function (e) {
      if (e.gone) return fail();
      fail(e.message || "No connection. Reload to try again.");
    });
  }

  function render(p, who) {
    var box = $("groups");
    box.textContent = "";
    p.groups.forEach(function (g) {
      var h = document.createElement("h2");
      h.className = "group";
      h.textContent = g.label;
      box.appendChild(h);
      if (!g.decks.length) {
        var none = document.createElement("p");
        none.className = "muted";
        none.textContent = "No decks yet.";
        box.appendChild(none);
        return;
      }
      var ul = document.createElement("ul");
      ul.className = "decks";
      g.decks.forEach(function (d) {
        var li = document.createElement("li");
        var a = document.createElement("a");
        a.href = base + "/d/" + encodeURIComponent(d.id) + "#name=" + encodeURIComponent(who);
        var t = document.createElement("span");
        t.className = "deck-title";
        t.textContent = d.title;
        var c = document.createElement("span");
        var done = d.total && d.answered >= d.total;
        c.className = "deck-count" + (done ? " done" : "");
        c.textContent = done ? "✓ " + d.total : d.answered + " / " + d.total;
        a.appendChild(t);
        a.appendChild(c);
        li.appendChild(a);
        ul.appendChild(li);
      });
      box.appendChild(ul);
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
