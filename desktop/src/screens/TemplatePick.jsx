import { useState } from "react";
import { tryAct } from "../store.js";
import { Btn, Field, Confirm } from "../ui.jsx";

/* One line on what a template does to a reel, for the pickers. approval: also what it approves. */
export function templateSummary(t, s, approval = true) {
  const r = t.reel || {};
  const caps = r.captionsOn === false ? "no captions" : `${r.style || "default"} captions`;
  const track = (s.tracks || []).find((x) => x.id === r.music);
  const music = r.music === "none" ? "no music" : track ? track.title : `${r.music || "default"} music`;
  const names = (r.targets || []).map((id) => (s.targets || []).find((x) => x.id === id)?.name).filter(Boolean);
  const post = r.targets?.[0] === "none" ? "posts nowhere" : r.targets?.length ? `posts to ${names.join(", ") || "removed targets"}` : "posts everywhere";
  return [caps, music, post, approval && (t.autoApproveScore > 0 ? `approves ≥ ${t.autoApproveScore}` : "you approve")].filter(Boolean).join(" · ");
}

const plural = (n, w) => `${n} ${w}${n === 1 ? "" : "s"}`;

/* Put the lecture's template on the reels it has. Reels that are approved or have files have
   something to lose (their own settings, a render): those get a confirm first. */
export function ApplyTemplate({ s, src, label }) {
  const [ask, setAsk] = useState(false);
  const tpl = (s.templates || []).find((t) => t.id === src.templateId);
  const mine = s.candidates.filter((c) => c.sourceId === src.id && !c.discarded);
  const hasFile = (id) => s.renders.some((r) => r.candidateId === id && r.status === "done") || s.jobs.some((j) => j.kind === "render" && j.refId === id && (j.status === "running" || j.status === "queued"));
  const approved = mine.filter((c) => c.approved).length;
  const files = mine.filter((c) => hasFile(c.id)).length;
  if (!tpl || !mine.length) return null;
  const apply = async () => {
    setAsk(false);
    const ids = await tryAct("set_source_template", { id: src.id, templateId: tpl.id });
    if (!ids) return;
    const stale = ids.filter(hasFile);
    if (stale.length) await tryAct("render", { candidateIds: stale });
    tryAct("snapshot", {}, `${tpl.name} is on ${plural(ids.length, "reel")}${stale.length ? `. ${stale.length} render again` : ""}`);
  };
  const risky = approved > 0 || files > 0;
  return (
    <>
      <Btn small style={{ alignSelf: "flex-start" }} onClick={() => (risky ? setAsk(true) : apply())}>{label || `Apply to ${plural(mine.length, "reel")}`}{risky ? "…" : ""}</Btn>
      {ask && <Confirm text={`Put ${tpl.name} on ${plural(mine.length, "reel")}? ${[approved && `${plural(approved, "approved reel")} lose${approved === 1 ? "s" : ""} ${approved === 1 ? "its" : "their"} own settings`, files && `${plural(files, "reel")} render${files === 1 ? "s" : ""} again`].filter(Boolean).join(", and ")}.`} yes="Apply" no="Not now" onYes={apply} onNo={() => setAsk(false)} />}
    </>
  );
}

/* A lecture's template and its approval rule, wherever the lecture shows (import popup, Reels,
   Library). Choosing a template sets it for new reels; reels with nothing to lose take it at once,
   the others wait for "Apply to N reels…". "No template" also stops auto-approve (the core does). */
export default function TemplatePick({ s, src }) {
  const templates = s.templates || [];
  const tpl = templates.find((t) => t.id === src.templateId);
  const mine = s.candidates.filter((c) => c.sourceId === src.id && !c.discarded);
  const safe = !mine.some((c) => c.approved || s.renders.some((r) => r.candidateId === c.id && r.status === "done") || s.jobs.some((j) => j.kind === "render" && j.refId === c.id && (j.status === "running" || j.status === "queued")));
  const choose = (templateId) => {
    if (!templateId) return tryAct("set_source_template", { id: src.id, templateId: null }, "No template. You approve each reel.");
    const name = templates.find((t) => t.id === templateId)?.name;
    tryAct("set_source_template", { id: src.id, templateId, apply: safe }, safe && mine.length ? `${name} is on ${plural(mine.length, "reel")}` : `New reels get ${name}`);
  };
  const score = src.autoApproveScore || 0;
  const from = !tpl && s.candidates.find((c) => c.id === s.settings.lookFrom);
  return (
    <>
      <div className="grid2">
        <Field label="Template">
          <select className="input" value={src.templateId || ""} onChange={(e) => choose(e.target.value)}>
            <option value="">No template</option>
            {templates.map((t) => <option key={t.id} value={t.id}>{t.name}</option>)}
          </select>
        </Field>
        <Field label="New reels">
          <select className="input" value={score} onChange={(e) => tryAct("update_source", { id: src.id, patch: { autoApproveScore: +e.target.value } }, +e.target.value ? `New reels scored ${e.target.value}+ are approved` : "You approve each reel")}>
            <option value={0}>You approve each</option>
            {[...new Set([5, 6, 7, 8, 9, 10, score])].filter(Boolean).sort((a, b) => a - b).map((n) => <option key={n} value={n}>Approved at {n}+</option>)}
          </select>
        </Field>
      </div>
      <span className="hint">{tpl ? templateSummary(tpl, s, false) : from ? `New reels get ${plural((s.settings.lookKeys || []).length, "setting")} from "${from.title}".` : templates.length ? "New reels get the default look." : "Save a reel as a template on the Reels screen."}</span>
      <ApplyTemplate s={s} src={src} />
    </>
  );
}
