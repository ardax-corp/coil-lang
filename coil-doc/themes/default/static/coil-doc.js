// coil doc: search box (index from search-index.js) and dark mode toggle.
(function () {
  const script = document.currentScript;
  const root = (script && script.dataset.root) || "";
  const input = document.getElementById("search");
  const list = document.getElementById("search-results");
  const toggle = document.getElementById("theme-toggle");
  const index = window.COIL_DOC_INDEX || [];
  let active = 0;

  toggle?.addEventListener("click", () => {
    const dark = matchMedia("(prefers-color-scheme: dark)").matches;
    const cur = document.documentElement.dataset.theme || (dark ? "dark" : "light");
    const next = cur === "dark" ? "light" : "dark";
    document.documentElement.dataset.theme = next;
    localStorage.setItem("coil-doc-theme", next);
  });

  function score(entry, q) {
    const l = entry.l.toLowerCase();
    const last = l.split("::").pop();
    if (last === q) return 0;
    if (last.startsWith(q)) return 1;
    if (l.includes(q)) return 2;
    if (entry.s && entry.s.toLowerCase().includes(q)) return 3;
    return -1;
  }

  function render(q) {
    list.innerHTML = "";
    if (!q) { list.hidden = true; return; }
    const hits = index
      .map((e) => [score(e, q), e])
      .filter(([s]) => s >= 0)
      .sort((a, b) => a[0] - b[0] || a[1].l.length - b[1].l.length)
      .slice(0, 40);
    for (const [, e] of hits) {
      const li = document.createElement("li");
      const a = document.createElement("a");
      a.href = /^(\/|https?:)/.test(e.u) ? e.u : root + e.u;
      a.innerHTML = "<code></code><span class=k></span><span class=s></span>";
      a.children[0].textContent = e.l;
      a.children[1].textContent = e.k;
      a.children[2].textContent = e.s || "";
      li.appendChild(a);
      list.appendChild(li);
    }
    active = 0;
    mark();
    list.hidden = hits.length === 0;
  }

  function mark() {
    [...list.children].forEach((li, i) => li.classList.toggle("active", i === active));
  }

  input?.addEventListener("input", () => render(input.value.trim().toLowerCase()));
  input?.addEventListener("keydown", (ev) => {
    const n = list.children.length;
    if (ev.key === "ArrowDown") { active = (active + 1) % n; mark(); ev.preventDefault(); }
    else if (ev.key === "ArrowUp") { active = (active + n - 1) % n; mark(); ev.preventDefault(); }
    else if (ev.key === "Enter" && n) { list.children[active].querySelector("a").click(); }
    else if (ev.key === "Escape") { input.value = ""; render(""); input.blur(); }
  });
  document.addEventListener("keydown", (ev) => {
    if (ev.key === "/" && document.activeElement !== input) { ev.preventDefault(); input.focus(); }
  });
  document.addEventListener("click", (ev) => { if (!list.contains(ev.target) && ev.target !== input) list.hidden = true; });
})();
