// callmemaybe dashboard.
//
// Talks to the API at /ui/api. People sign in with Google (if configured) or
// through a proxy in front of /ui. Every string from the server is added as
// text (never as HTML), because incident titles and summaries come from
// Grafana alerts.

const API = "/ui/api";
const REFRESH_MS = 15000;
/** Give up on an API call after this, so a stalled request can't leave a
 * button disabled or a view waiting for good. */
const API_TIMEOUT_MS = 30000;
const BY_KEY = "callmemaybe.by";
const SIGNED_OUT = "/ui/auth/signed-out";
/** Where to come back to after signing in (sessionStorage). */
const RETURN_KEY = "callmemaybe.return";

/** The signed-in user (from Google or the proxy), or null if there's no
 * sign-in (or /me hasn't answered yet: see meKnown). */
let me = null;
/** Whether /me has answered. Until it has, it's asked again on each refresh. */
let meKnown = false;
/** The current view's refresh function. */
let refreshView = null;
/** Bumped on every navigation, so a slow refresh can't draw over a newer view. */
let generation = 0;

// --- Helpers ---------------------------------------------------------------

/** Build an element. Children that aren't nodes are added as text. */
function h(tag, attrs = {}, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v == null || v === false) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "class") el.className = v;
    else el.setAttribute(k, v === true ? "" : String(v));
  }
  for (const c of children.flat()) {
    if (c == null || c === false) continue;
    el.append(c instanceof Node ? c : String(c));
  }
  return el;
}

/** Call the API. With `signedOut`, a Google "not signed in" answer returns
 * `signedOut` instead of sending the browser to sign in. */
async function api(method, path, body, { signedOut } = {}) {
  const opts = {
    method,
    credentials: "same-origin",
    headers: { "X-Callmemaybe-Dashboard": "1", Accept: "application/json" },
    signal: AbortSignal.timeout(API_TIMEOUT_MS),
  };
  if (body !== undefined) {
    opts.headers["Content-Type"] = "application/json";
    opts.body = JSON.stringify(body);
  }
  let resp;
  let text;
  try {
    resp = await fetch(API + path, opts);
    text = await resp.text();
  } catch (e) {
    if (e.name === "TimeoutError") throw new Error("The server didn't answer in time. Try again.");
    throw e;
  }
  const signIn = resp.status === 401 && resp.headers.get("X-Callmemaybe-Sign-In");
  if (signIn && signedOut !== undefined) return signedOut;
  if (signIn) {
    // Google sign-in, and not signed in or the session expired. Come back
    // to this page (e.g. an incident) afterwards.
    if (location.hash.startsWith("#/")) sessionStorage.setItem(RETURN_KEY, location.hash);
    location.assign(signIn);
    throw new Error("Signing in again…");
  }
  if (!resp.ok) {
    throw new Error(`${resp.status} ${text.trim() || resp.statusText}`);
  }
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    // A sign-in page instead of JSON: the proxy session has probably expired.
    throw new Error("Unexpected response. Your sign-in may have expired: reload the page.");
  }
}

const dateFmt = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });

/** A time in the browser's time zone, with UTC on hover. */
function time(iso) {
  if (!iso) return h("span", { class: "muted" }, "—");
  const d = new Date(iso);
  return h("time", { datetime: iso, title: d.toISOString().replace(".000Z", "Z") }, dateFmt.format(d));
}

/** "5m ago" or "in 2h". */
function relative(iso) {
  const secs = Math.round((new Date(iso) - Date.now()) / 1000);
  const abs = Math.abs(secs);
  const [n, unit] =
    abs < 60 ? [abs, "s"] :
    abs < 3600 ? [Math.floor(abs / 60), "m"] :
    abs < 86400 ? [Math.floor(abs / 3600), "h"] :
    [Math.floor(abs / 86400), "d"];
  return secs < 0 ? `${n}${unit} ago` : `in ${n}${unit}`;
}

function ago(iso) {
  const d = new Date(iso);
  return h("time", { datetime: iso, title: d.toISOString().replace(".000Z", "Z") }, relative(iso));
}

/** Name to record acknowledgements and silences under, if the proxy doesn't say. */
function by() {
  if (me || !meKnown) return undefined;
  return (localStorage.getItem(BY_KEY) || "").trim() || undefined;
}

/** Whether the error shown came from a refresh, which the next good refresh
 * clears. Other errors (an action that failed) stay until the next action. */
let refreshFailed = false;

function showError(err, { fromRefresh = false } = {}) {
  const el = document.getElementById("error");
  refreshFailed = Boolean(err) && fromRefresh;
  if (err) {
    el.textContent = err instanceof Error ? err.message : String(err);
    el.hidden = false;
  } else {
    el.hidden = true;
  }
}

/** Keys of controls whose action is still running. A refresh that draws
 * them again draws them disabled, so they can't be pressed twice. */
const busy = new Set();
/** Counts finished actions. A refresh that began before an action finished
 * may hold the state from before it, so it doesn't draw (see refreshOnce). */
let actionsDone = 0;
/** The key of a control that had focus when its action finished, for the
 * next redraw to focus (the control itself stays disabled until then). */
let focusAfterAction = null;

/** The control in the view with `key`, if there is one. */
function control(key) {
  return key ? document.querySelector(`#view [data-key="${CSS.escape(key)}"]`) : null;
}

/** Run `fn` with `button` disabled, then refresh. */
async function act(button, fn) {
  const key = button.dataset.key;
  const hadFocus = document.activeElement === button;
  if (key) busy.add(key);
  button.disabled = true;
  let done = false;
  try {
    await fn();
    done = true;
    showError(null);
  } catch (e) {
    showError(e);
  } finally {
    actionsDone++;
    if (key) busy.delete(key);
    if (done && key) {
      // A control drawn from the data stays disabled until the refresh
      // below draws the new state, so it can't be pressed twice.
      if (hadFocus) focusAfterAction = key;
    } else {
      // Nothing changed (or it's a form's own button): use it again now.
      // A refresh may have drawn the button again meanwhile.
      button.disabled = false;
      const now = key ? control(key) : button;
      if (now) now.disabled = false;
      // Disabling a button, or drawing it again, drops its focus; give it back.
      if (hadFocus && document.activeElement === document.body) {
        if (now?.isConnected) now.focus();
        else if (key) focusNearby();
      }
    }
  }
  await refresh();
}

/** A table that scrolls sideways on its own on a narrow screen, rather than
 * making the whole page wider than the screen. */
function scrollTable(...children) {
  return h("div", { class: "scroll" }, h("table", {}, ...children));
}

function statusCell(status) {
  return h("span", { class: `status ${status}` }, status);
}

// --- Shared pieces ---------------------------------------------------------

function banner(silenced) {
  const el = document.getElementById("banner");
  if (!silenced) {
    el.hidden = true;
    return;
  }
  el.replaceChildren(
    "Paging is silenced until ",
    time(silenced.ends_at),
    silenced.reason ? ` (${silenced.reason})` : "",
    ". Incidents are still tracked. ",
    h("a", { href: "#/silences" }, "Manage silences"),
  );
  el.hidden = false;
}

function incidentTable(list) {
  if (list.length === 0) return h("p", { class: "muted" }, "No incidents.");
  return scrollTable(
    h("thead", {}, h("tr", {},
      h("th", {}, "#"), h("th", {}, "Status"), h("th", {}, "Title"),
      h("th", {}, "Opened"), h("th", {}, "Acknowledged by"))),
    h("tbody", {}, list.map((inc) => h("tr", {},
      h("td", {}, inc.number),
      h("td", {}, statusCell(inc.status)),
      h("td", { class: "wrap" }, h("a", {
        href: `#/incident/${encodeURIComponent(inc.id)}`,
        "data-key": `incident:${inc.id}`,
      }, inc.title)),
      h("td", {}, ago(inc.created_at)),
      h("td", { class: "wrap" }, inc.acknowledged_by ?? "")))));
}

/** The most the API returns per list. Open incidents and active silences
 * are asked for in full up to this; a note says when a list is cut off. */
const LIST_LIMIT = 500;

/** "Showing the newest N" when `list` filled a request for `limit`. */
function cutOff(list, limit) {
  return list.length >= limit
    ? h("p", { class: "muted" }, `Showing the newest ${limit}. Use the API for older ones.`)
    : "";
}

/** The `data-key` of the focused control in the view, if it has one. Controls
 * that are drawn again on every refresh carry a key, so focus can follow. */
function focusedKey() {
  const el = document.activeElement;
  return el && el.closest("#view") ? el.dataset.key ?? null : null;
}

/** Put focus back on the control with `key`, if a redraw took it away. */
function restoreFocus(key) {
  if (!key || document.activeElement !== document.body) return;
  const el = control(key);
  // A busy control can't take focus; act() gives it back when it's done.
  if (el && !el.disabled) el.focus();
  else if (!el) focusNearby();
}

/** Focus the view's next best place when the focused control is gone (an
 * incident acknowledged, a silence ended): another action, or the heading. */
function focusNearby() {
  const el = document.querySelector("#view .actions button:not(:disabled)")
    ?? document.querySelector("#view h1");
  if (!el) return;
  if (el.tagName === "H1") el.tabIndex = -1;
  el.focus();
}

// --- Views -----------------------------------------------------------------
// Each view draws its fixed parts (forms) once and returns a refresh function.
// That fetches the view's data and returns a function that draws it, so a
// refresh doesn't wipe what someone is typing, and the drawing happens in one
// step that can keep focus where it was.

function overview(main) {
  const people = h("div", { class: "grid" });
  const open = h("div");
  const title = h("input", { name: "title", required: true, class: "wide", maxlength: 200 });
  const summary = h("input", { name: "summary", class: "wide", placeholder: "Read out on the call" });
  const send = h("button", { type: "submit" }, "Page now");
  const form = h("form", {
    onsubmit: (e) => {
      e.preventDefault();
      if (!confirm("Page whoever is on call now?")) return;
      act(send, async () => {
        const inc = await api("POST", "/incidents", {
          title: title.value.trim(),
          summary: summary.value.trim() || undefined,
        });
        form.reset();
        location.hash = `#/incident/${encodeURIComponent(inc.id)}`;
      });
    },
  }, h("label", {}, "Title", title), h("label", {}, "Summary", summary), send);

  main.append(
    h("h1", {}, "Overview"), people,
    h("h2", {}, "Open incidents"), open,
    h("h2", {}, "Page now"), h("div", { class: "card" }, form),
  );
  return async (oc) => {
    const list = await api("GET", `/incidents?limit=${LIST_LIMIT}`);
    return () => {
      people.replaceChildren(
        h("div", { class: "card" },
          h("div", { class: "muted" }, oc.oncall.is_override ? "On call (override)" : "On call"),
          h("div", { class: "big" }, oc.oncall.person.name),
          h("div", { class: "muted" }, "until ", time(oc.oncall.until))),
        h("div", { class: "card" },
          h("div", { class: "muted" }, "Backup"),
          h("div", { class: "big" }, oc.next.name),
          h("div", { class: "muted" }, "next in rotation")),
      );
      open.replaceChildren(cutOff(list, LIST_LIMIT), incidentTable(list));
    };
  };
}

function incidents(main) {
  const all = h("input", { type: "checkbox", onchange: () => refresh() });
  const table = h("div");
  main.append(
    h("h1", {}, "Incidents"),
    h("label", { class: "toggle" }, all, "Show resolved incidents"),
    table,
  );
  return async () => {
    const list = await api("GET", `/incidents?limit=${LIST_LIMIT}${all.checked ? "&all=true" : ""}`);
    return () => table.replaceChildren(cutOff(list, LIST_LIMIT), incidentTable(list));
  };
}

function incident(main, id) {
  const box = h("div");
  main.append(h("p", {}, h("a", { href: "#/incidents" }, "← Incidents")), box);
  const path = `/incidents/${encodeURIComponent(id)}`;
  return async (oc) => {
    const { incident: inc, calls, next_page: np } = await api("GET", path);
    const actions = h("div", { class: "actions" });
    if (inc.status === "triggered") {
      const ack = h("button", {
        "data-key": `ack:${inc.id}`,
        onclick: () => act(ack, () => api("POST", `${path}/ack`, { by: by() })),
      }, "Acknowledge");
      actions.append(ack);
    }
    if (inc.status !== "resolved") {
      const resolve = h("button", {
        class: "secondary",
        "data-key": `resolve:${inc.id}`,
        onclick: () => {
          if (confirm(`Resolve #${inc.number}?`)) act(resolve, () => api("POST", `${path}/resolve`));
        },
      }, "Resolve");
      actions.append(resolve);
    }
    // Where escalation goes next, as the server works it out.
    let escalation = "—";
    let next = "—";
    if (np) {
      escalation = `step ${np.step} of ${np.steps}, attempt ${np.attempt} of ${np.attempts}`
        + (np.cycles > 1 ? `, round ${np.cycle} of ${np.cycles}` : "");
      next = oc.silenced ? h("span", {}, time(np.at), " (held by a silence)") : time(np.at);
    } else if (inc.status === "triggered") {
      escalation = h("span", { class: "muted" }, "finished: nobody more will be paged");
    }
    return () => box.replaceChildren(
      h("h1", { class: "wrap", tabindex: -1, "data-key": `heading:${inc.id}` }, `#${inc.number} ${inc.title}`),
      h("div", { class: "card" },
        h("p", { class: "summary" }, inc.summary),
        h("dl", {},
          h("dt", {}, "Status"), h("dd", {}, statusCell(inc.status)),
          h("dt", {}, "Opened"), h("dd", {}, time(inc.created_at)),
          h("dt", {}, "Updated"), h("dd", {}, time(inc.updated_at)),
          h("dt", {}, "Acknowledged"), h("dd", {}, time(inc.acknowledged_at),
            inc.acknowledged_by ? ` by ${inc.acknowledged_by}` : ""),
          h("dt", {}, "Resolved"), h("dd", {}, time(inc.resolved_at)),
          h("dt", {}, "Next page"), h("dd", {}, escalation),
          h("dt", {}, "Due"), h("dd", {}, next),
        ),
        actions),
      h("h2", {}, "Pages"),
      calls.length === 0
        ? h("p", { class: "muted" }, "Nobody has been paged yet.")
        : scrollTable(
          h("thead", {}, h("tr", {},
            h("th", {}, "Time"), h("th", {}, "Via"), h("th", {}, "Person"),
            h("th", {}, "Phone"), h("th", {}, "Result"))),
          h("tbody", {}, calls.map((c) => h("tr", {},
            h("td", {}, time(c.created_at)),
            h("td", {}, c.channel === "sms" ? "text" : "call"),
            h("td", {}, c.person),
            h("td", {}, c.phone),
            h("td", { class: "wrap" }, c.error ? `failed: ${c.error}` : "sent"))))),
    );
  };
}

function silences(main) {
  const mode = h("select", {},
    h("option", { value: "for" }, "For"),
    h("option", { value: "until" }, "Until"));
  const dur = h("input", { placeholder: "2h", pattern: "[0-9]+[smhd]", title: "e.g. 30m, 2h, 1d", required: true, size: 6 });
  const until = h("input", { type: "datetime-local", disabled: true });
  const untilLabel = h("label", { hidden: true }, "Ends", until);
  const durLabel = h("label", {}, "Duration", dur);
  mode.addEventListener("change", () => {
    const isFor = mode.value === "for";
    durLabel.hidden = !isFor;
    untilLabel.hidden = isFor;
    // Disabled inputs aren't validated, so a bad hidden value can't block
    // the form.
    dur.disabled = !isFor;
    until.disabled = isFor;
    until.required = !isFor;
  });
  const reason = h("input", { class: "wide", maxlength: 500, placeholder: "db maintenance" });
  const start = h("button", { type: "submit" }, "Silence paging");
  const form = h("form", {
    onsubmit: (e) => {
      e.preventDefault();
      const body = { reason: reason.value.trim() || undefined, by: by() };
      if (mode.value === "for") body.for = dur.value.trim();
      else body.until = new Date(until.value).toISOString();
      act(start, async () => {
        await api("POST", "/silences", body);
        form.reset();
        mode.dispatchEvent(new Event("change"));
      });
    },
  }, h("label", {}, "Silence", mode), durLabel, untilLabel, h("label", {}, "Reason", reason), start);

  const all = h("input", { type: "checkbox", onchange: () => refresh() });
  const table = h("div");
  main.append(
    h("h1", {}, "Silences"),
    h("p", { class: "muted" },
      "A silence holds all calls and texts until it ends. Incidents are still opened, ",
      "acknowledged and resolved. At most 7 days."),
    h("div", { class: "card" }, form),
    h("label", { class: "toggle" }, all, "Show ended silences"),
    table,
  );
  return async () => {
    const list = await api("GET", `/silences?limit=${LIST_LIMIT}${all.checked ? "&all=true" : ""}`);
    if (list.length === 0) {
      return () => table.replaceChildren(
        h("p", { class: "muted" }, all.checked ? "No silences." : "No active silences."));
    }
    return () => table.replaceChildren(cutOff(list, LIST_LIMIT), scrollTable(
      h("thead", {}, h("tr", {},
        h("th", {}, "State"), h("th", {}, "From"), h("th", {}, "Until"),
        h("th", {}, "Reason"), h("th", {}, "By"), h("th", {}, ""))),
      h("tbody", {}, list.map((s) => {
        const end = h("button", {
          class: "danger",
          "data-key": `end:${s.id}`,
          onclick: () => {
            if (confirm("End this silence? Paging resumes now.")) {
              act(end, () => api("DELETE", `/silences/${encodeURIComponent(s.id)}`, { by: by() }));
            }
          },
        }, "End now");
        const state = s.active ? "active" : s.removed_at ? `ended early by ${s.removed_by}` : "ended";
        return h("tr", {},
          h("td", {}, state),
          h("td", {}, time(s.starts_at)),
          h("td", {}, time(s.removed_at ?? s.ends_at)),
          h("td", { class: "wrap" }, s.reason ?? ""),
          h("td", { class: "wrap" }, s.created_by),
          h("td", {}, s.active ? end : ""));
      }))));
  };
}

function schedule(main) {
  const table = h("div");
  main.append(
    h("h1", {}, "Schedule"),
    h("p", { class: "muted" }, "The next 4 weeks. The schedule is set in the config file."),
    table,
  );
  return async () => {
    const { shifts, truncated, to } = await api("GET", "/schedule?days=28");
    const note = truncated
      ? h("p", { class: "muted" }, "The schedule changes too often to list 4 weeks; shown until ", time(to), ".")
      : null;
    return () => table.replaceChildren(note ?? "", scrollTable(
      h("thead", {}, h("tr", {},
        h("th", {}, "On call"), h("th", {}, "From"), h("th", {}, "Until"), h("th", {}, ""))),
      h("tbody", {}, shifts.map((s, i) => h("tr", {},
        h("td", {}, s.person),
        h("td", {}, i === 0 ? "now" : time(s.start)),
        h("td", {}, time(s.end)),
        h("td", { class: "muted" }, s.is_override ? "override" : ""))))));
  };
}

// --- Routing and refresh ---------------------------------------------------

const routes = [
  [/^#?\/?$/, overview, "#/"],
  [/^#\/incidents$/, incidents, "#/incidents"],
  [/^#\/incident\/([^/]+)$/, incident, "#/incidents"],
  [/^#\/silences$/, silences, "#/silences"],
  [/^#\/schedule$/, schedule, "#/schedule"],
];

function navigate() {
  generation++;
  focusAfterAction = null;
  const main = document.getElementById("view");
  main.replaceChildren();
  showError(null);
  const hash = location.hash || "#/";
  for (const [re, view, nav] of routes) {
    const m = hash.match(re);
    if (!m) continue;
    for (const a of document.querySelectorAll("nav a")) {
      a.classList.toggle("active", a.getAttribute("href") === nav);
    }
    refreshView = view(main, ...m.slice(1).map(decodeURIComponent));
    refresh();
    return;
  }
  main.append(h("p", {}, "Not found. ", h("a", { href: "#/" }, "Overview")));
  refreshView = null;
}

/** The current view's refreshes: the one in progress, and whether another
 * was asked for meanwhile. A new view starts afresh, so a stalled refresh of
 * the old view doesn't hold up the new one. */
let refreshes = { gen: -1, running: null, again: false };

/** Refresh one at a time within a view, so an older answer can't draw over
 * a newer one. Asks that come in meanwhile are folded into one more refresh. */
function refresh() {
  if (refreshes.gen !== generation) refreshes = { gen: generation, running: null, again: false };
  const r = refreshes;
  if (r.running) {
    r.again = true;
    return r.running;
  }
  r.running = (async () => {
    try {
      do {
        r.again = false;
        await refreshOnce(r.gen);
      } while (r.again && r.gen === generation);
    } finally {
      r.running = null;
    }
  })();
  return r.running;
}

async function refreshOnce(gen) {
  const actions = actionsDone;
  try {
    if (!meKnown) await loadMe();
    const oc = await api("GET", "/oncall");
    if (gen !== generation) return;
    // An action finished meanwhile, so this may be the state from before
    // it (an enabled Acknowledge, say). act() has asked for another refresh.
    if (actions !== actionsDone) return;
    // Drawn now, so the banner stays right even if the view's request fails.
    banner(oc.silenced);
    const draw = refreshView ? await refreshView(oc) : null;
    if (gen !== generation || actions !== actionsDone) return;
    if (draw) {
      // Keep focus on a control that is drawn again.
      const onBody = document.activeElement === document.body;
      const key = focusedKey() ?? (onBody ? focusAfterAction : null);
      focusAfterAction = null;
      draw();
      for (const k of busy) {
        const el = control(k);
        if (el) el.disabled = true;
      }
      restoreFocus(key);
    }
    document.getElementById("updated").textContent = `Updated ${new Date().toLocaleTimeString()}`;
    if (refreshFailed) showError(null);
  } catch (e) {
    if (gen === generation) showError(e, { fromRefresh: true });
  }
}

/** Ask who is signed in, and show it (with Sign out), or the name box if
 * there's no sign-in. Throws if /me doesn't answer; refreshes try again. */
async function loadMe() {
  const info = await api("GET", "/me");
  if (meKnown) return;
  meKnown = true;
  me = info.user;
  const who = document.getElementById("who");
  if (me) {
    who.append("Signed in as ", h("strong", {}, me));
    if (info.sign_out) {
      const out = h("button", {
        class: "secondary",
        onclick: async () => {
          out.disabled = true;
          try {
            // Not signed in any more (expired, or signed out in another
            // tab) counts as signed out too.
            await api("POST", "/logout", undefined, { signedOut: null });
            location.assign(SIGNED_OUT);
          } catch (e) {
            showError(`Signing out failed: ${e.message}`);
            out.disabled = false;
          }
        },
      }, "Sign out");
      who.append(out);
    }
  } else {
    const name = h("input", {
      placeholder: "Your name",
      size: 12,
      value: localStorage.getItem(BY_KEY) || "",
      title: "Recorded on acknowledgements and silences",
      onchange: () => localStorage.setItem(BY_KEY, name.value.trim()),
    });
    who.append(h("label", {}, name));
  }
}

async function start() {
  const back = sessionStorage.getItem(RETURN_KEY);
  sessionStorage.removeItem(RETURN_KEY);
  if (back && back.startsWith("#/") && (location.hash === "" || location.hash === "#/")) {
    history.replaceState(null, "", back);
  }
  try {
    await loadMe();
  } catch (e) {
    showError(e, { fromRefresh: true });
  }
  window.addEventListener("hashchange", navigate);
  navigate();
  setInterval(() => {
    if (!document.hidden) refresh();
  }, REFRESH_MS);
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) refresh();
  });
}

start();
