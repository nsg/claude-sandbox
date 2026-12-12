use crate::portal_ui;

pub(crate) const STYLE: &str = r#"
[hidden]{display:none!important}
.pods{max-width:1120px}
.pod-list{display:grid;gap:16px}
.pod{padding:20px;display:grid;gap:18px;min-width:0}
.pod-head{display:flex;justify-content:space-between;align-items:flex-start;gap:12px}
.pod-head h3{font-size:17px;overflow-wrap:anywhere}
.pod-head p{margin-top:3px;color:var(--muted);font-size:13px;overflow-wrap:anywhere}
.pod .facts{margin-top:0}
.pod .facts div{flex-basis:max(130px,22%)}
.pod-empty{padding:36px 18px;border:1px dashed var(--border-strong);border-radius:14px;color:var(--muted);text-align:center}
.pod-empty b{display:block;color:var(--text);margin-bottom:4px}
.pod-foot{display:flex;justify-content:space-between;gap:8px 16px;flex-wrap:wrap;color:var(--faint);font-size:12.5px}
"#;

pub(crate) const SCRIPT: &str = r#"(function () {
  const REFRESH_MS = 15000;

  const el = (tag, className, text) => {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  };

  const dollars = amount => `$${(amount || 0).toFixed(2)}`;

  const span = milliseconds => {
    const minutes = Math.max(0, Math.floor(milliseconds / 60000));
    return minutes < 60 ? `${minutes}m` : `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
  };

  const over = pod => ["EXITED", "ERROR", "TERMINATED"].includes(pod.status);

  function left(pod) {
    if (over(pod)) return "Ended";
    const at = Date.parse(pod.stop_at);
    if (!Number.isFinite(at)) return "—";
    const remaining = at - Date.now();
    if (remaining <= 0) return "Ending";
    return remaining < 60000 ? "Under 1m" : span(remaining);
  }

  function age(pod) {
    const at = Date.parse(pod.created_at);
    return Number.isFinite(at) ? Math.max(0, Date.now() - at) : null;
  }

  function fact(label, value) {
    const cell = el("div");
    cell.append(el("span", "", label));
    cell.append(el("strong", "", value));
    return cell;
  }

  function statusChip(status) {
    const tone = status === "RUNNING" ? "green" : status === "ERROR" ? "red"
      : over({ status }) ? "gray" : "amber";
    const text = status ? status[0] + status.slice(1).toLowerCase() : "Unknown";
    return el("span", `chip ${tone}`, text);
  }

  function renderPod(pod) {
    const card = el("article", "card pod");
    const head = el("div", "pod-head");
    const title = el("div");
    title.append(el("h3", "mono", pod.name));
    title.append(el("p", "", [pod.hardware, pod.image].filter(Boolean).join(" · ")));
    head.append(title, statusChip(pod.status));
    card.append(head);

    const facts = el("div", "facts");
    const lived = age(pod);
    facts.append(fact("Time left", left(pod)));
    facts.append(fact("Age", lived === null ? "—" : span(lived)));
    facts.append(fact("Cost per hour", dollars(pod.cost)));
    // A stopped pod is not billed, and when it stopped is not known here.
    facts.append(fact("Cost so far", lived === null || over(pod)
      ? "—" : `about ${dollars(pod.cost * lived / 3600000)}`));
    card.append(facts);
    return card;
  }

  function render(pods) {
    const list = document.getElementById("pod-list");
    if (!pods.length) {
      const empty = el("div", "pod-empty");
      empty.append(el("b", "", "No pods"));
      empty.append("Agents rent one with pod launch; it appears here while it exists.");
      list.replaceChildren(empty);
    } else {
      list.replaceChildren(...pods.map(renderPod));
    }
    const active = pods.filter(pod => !over(pod));
    const ends = active.map(pod => Date.parse(pod.stop_at)).filter(Number.isFinite);
    document.getElementById("running").textContent = String(active.length);
    document.getElementById("hourly").textContent =
      dollars(active.reduce((total, pod) => total + (pod.cost || 0), 0));
    document.getElementById("last-end").textContent =
      ends.length ? span(Math.max(...ends) - Date.now()) : "—";
    document.getElementById("refreshed").textContent =
      `Refreshed ${new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" })} · every 15 seconds`;
  }

  async function refresh() {
    const error = document.getElementById("error");
    try {
      const response = await fetch("/api/pods", { cache: "no-store" });
      if (response.status === 401) {
        location.reload();
        return;
      }
      const data = await response.json();
      if (!response.ok) throw new Error(data.error || `HTTP ${response.status}`);
      render(Array.isArray(data.pods) ? data.pods : []);
      error.hidden = true;
    } catch (failure) {
      error.lastChild.textContent = `Could not read the pods: ${failure.message}. Retrying.`;
      error.hidden = false;
    }
    setTimeout(refresh, REFRESH_MS);
  }

  document.addEventListener("DOMContentLoaded", refresh);
})();
"#;

pub(crate) fn main() -> String {
    format!(
        r#"<main class="page pods"><div class="page-h"><h1>Runpod pods</h1><p>Pods rented by agents in any of your sandboxes, with what they cost and when they end.</p></div><section class="kpis" aria-label="Pod summary"><div class="card kpi"><span>Running</span><strong id="running">Loading…</strong></div><div class="card kpi"><span>Cost per hour</span><strong id="hourly">—</strong></div><div class="card kpi"><span>All leases end within</span><strong id="last-end">—</strong></div></section><div class="flash error" id="error" role="alert" hidden>{}<span></span></div><section class="pod-list" id="pod-list" aria-live="polite"></section><footer class="pod-foot"><span>A pod is deleted when its time runs out unless the agent renews it. Other pods on the account are not shown.</span><span id="refreshed">Refreshes every 15 seconds</span></footer></main>"#,
        portal_ui::ICON_WARN
    )
}

pub(crate) fn disabled_main() -> String {
    r#"<main class="page pods"><div class="page-h"><h1>Runpod pods</h1></div><div class="pod-empty"><b>The Runpod pod bridge is off</b>Start the sandbox with <code>--pod</code> to let agents rent pods and see them here.</div></main>"#.to_string()
}
