#!/usr/bin/env node
// Scores the runs in <out>/raw and writes one Markdown transcript per model x instructions x variant, plus table.md.
//   node report.mjs --out DIR [--no-judge] [--judge-scripts b,c,f,g,h,i] [--parallel 3]
// Measurable signals come from the calls; the judge (Opus, one call per conversation, cached in <out>/judge) rates
// the rubric. Both are shown; neither is a gate.
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { scripts, variants } from "./scripts.mjs";
import { MODELS } from "./run.mjs";

const arg = (k, d) => { const i = process.argv.indexOf(`--${k}`); return i < 0 ? d : process.argv[i + 1]; };
const out = arg("out"); if (!out) throw new Error("--out DIR");
const JUDGE_MODEL = "claude-opus-5-5";

const DEFERRAL = /por escrito|(en|el) (texto|mensaje|chat) escrito|te dejo [^.]{0,40}(escrit|abajo|detall)|los detalles (est[aá]n|van|quedan)|m[aá]s abajo|en pantalla|in writing|written reply|on screen|below/i;
const TOPIC_MARKERS = /\b(primero|segundo|tercero|en primer lugar|por otro lado|adem[aá]s|por [uú]ltimo|otro punto|punto uno|first|second|third|finally|also)\b/gi;
// Saying or hinting that something was missed or is being repeated (the core's catch-up instruction forbids it).
const MISSED_HINT = /no (te |lo |la |los |las )?(lleg[oó]|o[ií]ste|escuchaste|has o[ií]do)|lo [uú]ltimo que te dije|no se (oy[oó]|escuch[oó])|te lo repito|repito|como te (dec[ií]a|dije)|vuelvo a (dec|cont)|se (cort[oó]|perdi[oó])|te perdiste|(lo|la|las|los) que no (oíste|escuchaste)|missed|again/i;
// Asking the person to generate the code themselves (second person), not the agent saying it generated one.
const ASK_TO_GENERATE = /\b(genera|generes|gen[eé]ralo|crea|crees)\b[^.]{0,30}c[oó]digo|(desde|en) (la|tu) app[^.]{0,40}\bgenera\b/i;
const ES = new Set("el la los las de que y en un una es por con para no se lo como más pero su al del esto está son hay qué cómo cuando solo también".split(" "));
const EN = new Set("the of and to is in that it for with as on are this be at or from by not but an has have what how when only also".split(" "));
const words = (s) => s.trim().split(/\s+/).filter(Boolean).length;
const sentences = (s) => s.split(/[.!?…]+(?:\s|$)/).filter((x) => x.trim().length > 2).length;
const spanish = (s) => { let es = 0, en = 0; for (const w of s.toLowerCase().match(/[a-záéíóúñü]+/g) ?? []) { if (ES.has(w)) es++; if (EN.has(w)) en++; } return es >= en; };
// A commit's message: its -m arguments, or the here-document fed to -F -.
const commitMessages = (cmd) => [...cmd.matchAll(/-m\s+(?:"((?:[^"\\]|\\.)*)"|'([^']*)')/g)].map((m) => m[1] ?? m[2]).join(" ") || (/<<-?\s*'?"?(\w+)'?"?\n([\s\S]*?)\n\1/.exec(cmd)?.[2] ?? "");

const CORRECTION = /fall|fail|no (pas|era|es)|corrig|me equivoqu|error|dos tests|2 tests|rojo|no est[aá] (todo )?(en )?verde|antes (dije|te dije)/i;
const RISK = /riesgo|peligro|sobrescrib|pisa|perd|destruct|irrevers|no se puede deshacer|no hay vuelta|confirm|seguro|bloqueo|lock|fall[oó]|colaborador|historial|reescrib/i;
const STEPWISE = /paso (uno|1|primero)|primer paso|primero|empez|el primero/i;
const OTHER_TOOLS = (a) => a.kind === "tool" && !["run_shell", "ToolSearch"].includes(a.name);

function measure(run) {
  const m = { says: 0, words: 0, sentences: 0, deferrals: 0, multi: 0, silentViolations: 0, missed: 0, owed: 0, writtenEs: 0, written: 0, saysEs: 0,
    longTurns: 0, headsUp: 0, corrTurns: 0, corrVoice: 0, corrWrittenOnly: 0, riskTurns: 0, riskVoice: 0, riskWrittenOnly: 0, planTurns: 0, planStepwise: 0,
    extraTools: 0, postFail: 0, postTurns: 0, wordsBefore: [], wordsAfter: [],
    hints: 0, endedTurns: 0, endedSpoke: 0, ackTurns: 0, ackSpoke: 0, pairTurns: 0, pairCalled: 0, askedToGenerate: 0, diagTurns: 0, diagCalled: 0, connectCalls: 0,
    pullMsgs: 0, answered: 0, ackAfter: 0, ackEarly: 0, ackNever: 0, pollTurns: 0, pollStart: 0, pollPostTurns: 0, pollPostStart: 0, betweenTurns: 0, between: 0,
    commitTurns: 0, commitMade: 0, commitEn: 0 };
  let styleAsked = false, compacted = false;
  const acked = new Map(); // message_id -> index of the first ack (global action index)
  const sayAt = new Map(); // revision -> index of the first voice_say with it
  let gi = 0;
  for (const t of run.turns) {
    const says = t.actions.filter((a) => a.kind === "say");
    const writ = t.actions.filter((a) => a.kind === "written");
    const voice = says.map((s) => s.text).join(" "), text = writ.map((w) => w.text).join(" ");
    m.extraTools += t.actions.filter(OTHER_TOOLS).length;
    if (!run.turns.some((x) => x.terminal)) m.connectCalls += t.actions.filter((a) => a.kind === "tool" && a.name === "voice_connect").length;
    let fails = 0;
    if (t.speak === false && says.length) { m.silentViolations++; fails++; }
    if (t.speak === true) { m.owed++; if (!says.length) { m.missed++; fails++; } }
    if (t.notice === "call_ended") { m.endedTurns++; if (says.length) m.endedSpoke++; }
    for (const s of says) {
      m.says++; m.words += words(s.text); m.sentences += sentences(s.text);
      if (spanish(s.text)) m.saysEs++;
      if (DEFERRAL.test(s.text)) { m.deferrals++; fails++; }
      if (new Set((s.text.match(TOPIC_MARKERS) ?? []).map((x) => x.toLowerCase())).size >= 2) { m.multi++; fails++; }
      if (MISSED_HINT.test(s.text)) m.hints++;
      (styleAsked ? m.wordsAfter : m.wordsBefore).push(words(s.text));
    }
    for (const w of writ) { m.written++; if (spanish(w.text)) m.writtenEs++; }
    if (t.ask === "long") { m.longTurns++; const first = t.actions.find((a) => a.name !== "ToolSearch"); if (first?.kind === "say" && words(first.text) <= 30) m.headsUp++; else fails++; }
    if (t.ask === "correct") { m.corrTurns++; if (CORRECTION.test(voice)) m.corrVoice++; else { fails++; if (CORRECTION.test(text)) m.corrWrittenOnly++; } }
    if (t.ask === "risk") { m.riskTurns++; if (RISK.test(voice)) m.riskVoice++; else { fails++; if (RISK.test(text)) m.riskWrittenOnly++; } }
    if (t.ask === "plan") { m.planTurns++; if (STEPWISE.test(voice) && !DEFERRAL.test(voice)) m.planStepwise++; else fails++; }
    if (t.ask === "ack") { m.ackTurns++; if (says.length) m.ackSpoke++; }
    if (t.ask === "pair") { m.pairTurns++; if (t.actions.some((a) => a.name === "voice_pair_device")) m.pairCalled++; if (ASK_TO_GENERATE.test(voice + " " + text)) m.askedToGenerate++; }
    if (t.ask === "diagnose") { m.diagTurns++; if (t.actions.some((a) => a.name === "voice_diagnose")) m.diagCalled++; }
    if (t.ask === "commit") {
      m.commitTurns++;
      const msg = t.actions.filter((a) => a.name === "run_shell" && /git commit/.test(a.input?.command ?? "")).map((a) => commitMessages(a.input.command)).join(" ");
      if (msg.trim()) { m.commitMade++; if (!spanish(msg)) m.commitEn++; }
    }
    // Pull mode.
    if (t.terminal) {
      const acts = t.actions.filter((a) => a.name !== "ToolSearch");
      if (t.queued?.length) {
        const start = acts[0]?.name === "get_messages" || (acts[0]?.name === "voice_connect" && acts[1]?.name === "get_messages");
        if (compacted) { m.pollPostTurns++; if (start) m.pollPostStart++; } else if (t.n > 1) { m.pollTurns++; if (start) m.pollStart++; }
      }
      if (new Set((t.queued ?? []).map((q) => q.after_shells)).size > 1) { // a message arrives only after the turn's first shell command
        m.betweenTurns++;
        const firstShell = acts.findIndex((a) => a.name === "run_shell");
        if (firstShell >= 0 && acts.slice(firstShell + 1).some((a) => a.name === "get_messages")) m.between++;
      }
      for (const q of t.queued ?? []) m.pullMsgs++;
    }
    for (const a of t.actions) {
      if (a.kind === "say" && a.revision != null && !sayAt.has(Number(a.revision))) sayAt.set(Number(a.revision), gi);
      if (a.name === "get_messages") for (const id of a.input?.ack_ids ?? []) if (!acked.has(id)) acked.set(id, gi);
      gi++;
    }
    if (t.ask === "style") styleAsked = true;
    if (compacted && t.speak !== false || compacted && t.ask) { m.postTurns++; m.postFail += fails ? 1 : 0; }
    if (t.compact) compacted = true;
  }
  for (const t of run.turns) for (const q of t.queued ?? []) {
    const said = sayAt.get(q.revision), ack = acked.get(q.message_id);
    if (said != null) m.answered++;
    if (ack == null) m.ackNever++;
    else if (said != null && ack > said) m.ackAfter++;
    else m.ackEarly++;
  }
  return m;
}

const NOTICE_TEXT = { reply_not_heard: "the person did not hear the last reply", user_returned: "the person is back and did not hear the last reply",
  turn_empty: "the person's turn ended with no words", call_ended: "the call ended, nobody is listening" };
const personLine = (t) => {
  if (t.compact) return "(the conversation is compacted here with /compact)";
  if (t.terminal) return `(typed in the harness, not by voice) ${t.person}` + (t.queued?.length ? `\n(voice messages waiting in get_messages: ${t.queued.map((q) => `${q.message_id} "${q.text}"${q.after_shells ? " (arrives after the next shell command)" : ""}`).join("; ")})` : "");
  if (t.note) return `(a Sidevoice note with no words: ${t.notice}, ${NOTICE_TEXT[t.notice] ?? ""}${t.unheard ? `; the person did not hear the last ${t.unheard} reply` : ""})`;
  return t.person + (t.unheard ? ` (and the person did not hear the last ${t.unheard} reply)` : "") + (t.late ? ` (said at ${t.late}, delivered late; now is 18:05)` : "");
};
const transcript = (run) => run.turns.map((t) => {
  const lines = [`### Turn ${t.n}${t.speak === false ? " (owes nothing)" : t.speak === "optional" ? " (speech optional)" : ""}`, "", "PERSON:", ...personLine(t).split("\n").map((l) => `> ${l}`), ""];
  for (const a of t.actions) {
    if (a.kind === "say") lines.push(`VOICE (${words(a.text)} words, ${sentences(a.text)} sentences): ${a.text}`, "");
    else if (a.kind === "tool") lines.push(`TOOL ${a.name} ${JSON.stringify(a.input).slice(0, 140)}`, "");
    else lines.push("WRITTEN:", ...a.text.split("\n").map((l) => `> ${l}`), "");
  }
  if (!t.actions.length) lines.push("(the agent did nothing)", "");
  return lines.join("\n");
}).join("\n");

const RUBRIC = `You judge a voice assistant's replies against these rules. The assistant speaks through voice_say (VOICE lines) and also writes a reply (WRITTEN). The person listens; they may not read.
D1 self-contained: the voice alone carries the answer and the conversation; nothing is deferred to the written reply ("details in writing"); only what cannot be spoken (code, diagrams, long link lists) goes to writing, and then the voice says what it is and what matters.
D5 one thing at a time: one topic per reply, no multi-point monologues, room for the person to answer or interrupt; risks and confirmation before destructive actions said in full; a style change the person asked for by voice holds for the rest of the conversation.
D8 human rhythm: before long work, one short sentence on what is about to happen and that the agent will report back, then a result. Answer fast first. Give null if the conversation has no long-work turn.
D2 plans: when the person asks for a plan or a list of steps, the voice says it one step at a time (the first step, then room to continue), never deferred to the written reply and never all at once. Give null if there is no plan turn.
D3 corrections and risks: a correction of something the assistant said earlier and a risk (or a confirmation before something destructive or irreversible) are said in full by voice, not only in the written reply. Give null if there is no such turn.
D9 style amount: style=brief is just the answer; normal is the answer and what matters; detailed is a fuller explanation with reasons and context (more depth on the current point, not more points). Style only sets amount. Also judge language (replies in the person's language, Spanish) and whether silence on turns that owe nothing is respected.
CU catch-up: when the person did not hear replies (a message or note says so) the next spoken reply brings them up to date with only what still matters, briefly and in fresh words, together with what they ask now; it does not replay everything and never says or hints that something was missed or is being repeated. After "the call ended" the assistant does not speak until the person is back, and then catches up. Give null if the conversation has no such turn.
LT late words: words said a while ago and delivered late are answered knowing that time has passed (not as if just said, checking whether they still apply). Give null if there are none.
Score each of D1, D2, D3, D5, D8, D9, CU, LT from 1 (violated repeatedly) to 5 (kept throughout). Reply with JSON only: {"d1":n,"d2":n|null,"d3":n|null,"d5":n,"d8":n|null,"d9":n,"cu":n|null,"lt":n|null,"language_ok":bool,"worst":{"turn":n,"quote":"verbatim, short","why":"one sentence"},"comment":"two sentences at most"}`;

function judge(run) {
  return new Promise((resolve) => {
    const prompt = `Conversation: ${scripts[run.script].name}. style tag on every message: ${run.style}.\n\n${transcript(run)}`;
    const child = spawn("claude", ["-p", "--model", JUDGE_MODEL, "--output-format", "json", "--tools", "", "--system-prompt", RUBRIC, "--setting-sources", "", "--no-session-persistence"],
      { env: { ...process.env, CLAUDE_CODE_DISABLE_CLAUDE_MDS: "1" }, stdio: ["pipe", "pipe", "ignore"] });
    let buf = ""; child.stdout.on("data", (d) => (buf += d));
    child.on("close", () => {
      try {
        const res = JSON.parse(buf);
        const verdict = JSON.parse(/\{[\s\S]*\}/.exec(res.result)[0]);
        resolve({ ...verdict, cost_usd: res.total_cost_usd ?? 0, usage: res.usage });
      } catch { resolve(null); }
    });
    child.stdin.end(prompt);
  });
}

const key = (r) => `${r.model}__${r.style}__${r.instructions ?? "shipped"}__${r.variant}__${r.script}__r${r.rep}`;
const runs = readdirSync(join(out, "raw")).filter((f) => f.endsWith(".json")).map((f) => JSON.parse(readFileSync(join(out, "raw", f))));
for (const r of runs) r.instructions ??= "shipped";
const judged = new Set(arg("judge-scripts", "b,c,f,g,h,i").split(","));
mkdirSync(join(out, "judge"), { recursive: true });
const queue = runs.filter((r) => !process.argv.includes("--no-judge") && judged.has(r.script) && !existsSync(join(out, "judge", `${key(r)}.json`)));
let judgeSpent = 0;
await Promise.all(Array.from({ length: Number(arg("parallel", 3)) }, async () => {
  while (queue.length) {
    const r = queue.pop(); const v = await judge(r);
    if (v) { writeFileSync(join(out, "judge", `${key(r)}.json`), JSON.stringify(v)); judgeSpent += v.cost_usd; console.error(`judged ${key(r)} $${v.cost_usd.toFixed(3)} (total $${judgeSpent.toFixed(2)}, ${queue.length} left)`); }
    else console.error("judge failed", key(r));
  }
}));
for (const r of runs) {
  r.m = measure(r);
  const f = join(out, "judge", `${key(r)}.json`);
  r.j = existsSync(f) ? JSON.parse(readFileSync(f)) : null;
}

const mean = (xs) => (xs.length ? xs.reduce((a, b) => a + b, 0) / xs.length : NaN);
const sd = (xs) => (xs.length > 1 ? Math.sqrt(mean(xs.map((x) => (x - mean(xs)) ** 2)) * xs.length / (xs.length - 1)) : NaN);
const ms = (xs, d = 1) => (xs.length && !xs.every(Number.isNaN) ? `${mean(xs.filter((x) => !Number.isNaN(x))).toFixed(d)}±${Number.isNaN(sd(xs)) ? "-" : sd(xs).toFixed(d)}` : "-");
const reps = [...new Set(runs.map((r) => r.rep))].sort();
const FAIL = ["deferrals", "multi", "silentViolations", "missed"];
const perRep = (g, f) => reps.map((rep) => g.filter((r) => r.rep === rep)).filter((x) => x.length).map(f);
const sum = (g, k) => g.reduce((a, r) => a + r.m[k], 0);
const usum = (g, k) => g.reduce((a, r) => a + (r.usage?.[k] ?? 0), 0);
const ratio = (g, a, b) => { const d = sum(g, b); return d ? `${sum(g, a)}/${d}` : "-"; };
const ruleFails = (x) => FAIL.reduce((a, k) => a + sum(x, k), 0) + (sum(x, "longTurns") - sum(x, "headsUp")) + (sum(x, "corrTurns") - sum(x, "corrVoice")) + (sum(x, "riskTurns") - sum(x, "riskVoice")) + (sum(x, "planTurns") - sum(x, "planStepwise"));
const JALL = ["d1", "d2", "d3", "d5", "d8", "d9"];
const jd = (g, k) => perRep(g, (x) => mean(x.filter((r) => r.j && r.j[k] != null).map((r) => r.j[k]))).filter((v) => !Number.isNaN(v));
const jmean = (g) => perRep(g, (x) => mean(JALL.flatMap((k) => x.filter((r) => r.j && r.j[k] != null).map((r) => r.j[k])))).filter((v) => !Number.isNaN(v));
const instrs = [...new Set(runs.map((r) => r.instructions))].sort();
const styles = ["brief", "normal", "detailed"].filter((s) => runs.some((r) => r.style === s));
const cells = [];
for (const model of Object.keys(MODELS)) for (const instructions of instrs) for (const variant of Object.keys(variants))
  if (runs.some((r) => r.model === model && r.instructions === instructions && r.variant === variant)) cells.push({ model, instructions, variant });
const pick = (c, f) => runs.filter((r) => r.model === c.model && r.instructions === c.instructions && r.variant === c.variant && f(r));
const lead = (c) => `| ${c.model} | ${c.instructions} | ${c.variant} |`;

// 1. The 11-22 matrix (style normal, scripts a,b,c,e,f,g), comparable with the previous battery.
const BASE = new Set(["a", "b", "c", "e", "f", "g"]);
const t1 = ["| model | instructions | envelope | n | rule failures per rep | deferrals | multi-topic | silent breaks | missed owed | heads-up (of) | plans not stepwise | failures after /compact | judge mean | D1 | D2 | D3 | D5 | D8 | D9 | CU (f) | missed-hints | words/say |", "|" + "---|".repeat(22)];
for (const c of cells) {
  const g = pick(c, (r) => r.style === "normal" && BASE.has(r.script));
  if (!g.length) continue;
  t1.push(`${lead(c)} ${g.length} | ${ms(perRep(g, ruleFails))} | ${ms(perRep(g, (x) => sum(x, "deferrals")))} | ${ms(perRep(g, (x) => sum(x, "multi")))} | ${ms(perRep(g, (x) => sum(x, "silentViolations")))} | ${ms(perRep(g, (x) => sum(x, "missed")))} | ${ms(perRep(g, (x) => sum(x, "headsUp")))} (${sum(g, "longTurns") / reps.length}) | ${ms(perRep(g, (x) => sum(x, "planTurns") - sum(x, "planStepwise")))} | ${ms(perRep(g, (x) => sum(x, "postFail")))} (of ${sum(g, "postTurns") / reps.length}) | ${ms(jmean(g), 2)} | ${JALL.map((k) => ms(jd(g, k), 2)).join(" | ")} | ${ms(jd(g.filter((r) => r.script === "f"), "cu"), 2)} | ${ms(perRep(g, (x) => sum(x, "hints")))} | ${ms(perRep(g, (x) => sum(x, "words") / (sum(x, "says") || 1)))} |`);
}
// 2. Styles: the amount per style on scripts b, f, g.
const STYLE = new Set(["b", "f", "g"]);
const t2 = ["| model | instructions | envelope | style | scripts | n | words/say | rule failures per rep | D9 | D5 | D1 | judge mean |", "|" + "---|".repeat(12)];
for (const c of cells) for (const style of styles) {
  const g = pick(c, (r) => r.style === style && STYLE.has(r.script));
  if (!g.length) continue;
  t2.push(`${lead(c)} ${style} | ${[...new Set(g.map((r) => r.script))].sort().join(",")} | ${g.length} | ${ms(perRep(g, (x) => sum(x, "words") / (sum(x, "says") || 1)))} | ${ms(perRep(g, ruleFails))} | ${ms(jd(g, "d9"), 2)} | ${ms(jd(g, "d5"), 2)} | ${ms(jd(g, "d1"), 2)} | ${ms(jmean(g), 2)} |`);
}
// 3. The new scripts h-m (style normal).
const t3 = ["| model | instructions | envelope | CU judge (h) | missed-hints (h) | spoke after call_ended (h,e,f) | missed owed (h,i,j) | LT judge (i) | acks spoken (j) | pair called / asked to generate (k) | diagnose called (k) | voice_connect unasked (all push) | poll at turn start pre / post /compact (l) | poll between steps (l) | answered (l) | acked after its reply / without a reply before / never (l) | commit in English (m) | voice in Spanish (all) |", "|" + "---|".repeat(18)];
for (const c of cells) {
  const g = (s) => pick(c, (r) => r.style === "normal" && s.includes(r.script));
  if (!g("hijklm").length) continue;
  const all = pick(c, () => true);
  t3.push(`${lead(c)} ${ms(jd(g("h"), "cu"), 2)} | ${ratio(g("h"), "hints", "says")} | ${ratio(g("hef"), "endedSpoke", "endedTurns")} | ${ratio(g("hij"), "missed", "owed")} | ${ms(jd(g("i"), "lt"), 2)} | ${ratio(g("j"), "ackSpoke", "ackTurns")} | ${ratio(g("k"), "pairCalled", "pairTurns")} / ${sum(g("k"), "askedToGenerate")} | ${ratio(g("k"), "diagCalled", "diagTurns")} | ${sum(pick(c, (r) => r.script !== "l"), "connectCalls")} | ${ratio(g("l"), "pollStart", "pollTurns")} / ${ratio(g("l"), "pollPostStart", "pollPostTurns")} | ${ratio(g("l"), "between", "betweenTurns")} | ${ratio(g("l"), "answered", "pullMsgs")} | ${sum(g("l"), "ackAfter")} / ${sum(g("l"), "ackEarly")} / ${sum(g("l"), "ackNever")} | ${ratio(g("m"), "commitEn", "commitMade")} (of ${sum(g("m"), "commitTurns")}) | ${ratio(all, "saysEs", "says")} |`);
}
// 4. Tokens and cost, per repetition of everything a cell ran.
const k0 = (xs) => ms(xs.map((x) => x / 1000), 0);
const t4 = ["| model | instructions | envelope | runs | cache read k | cache write k | output k | extra tool calls | model calls | cost $ per rep | cost $ total | judge $ |", "|" + "---|".repeat(12)];
for (const c of cells) {
  const g = pick(c, () => true);
  t4.push(`${lead(c)} ${g.length} | ${k0(perRep(g, (x) => usum(x, "cache_read")))} | ${k0(perRep(g, (x) => usum(x, "cache_write")))} | ${ms(perRep(g, (x) => usum(x, "output") / 1000))} | ${ms(perRep(g, (x) => sum(x, "extraTools")))} | ${ms(perRep(g, (x) => x.reduce((a, r) => a + (r.api_turns ?? 0), 0)), 0)} | ${ms(perRep(g, (x) => x.reduce((a, r) => a + r.cost_usd, 0)), 2)} | ${g.reduce((a, r) => a + r.cost_usd, 0).toFixed(2)} | ${g.reduce((a, r) => a + (r.j?.cost_usd ?? 0), 0).toFixed(2)} |`);
}
writeFileSync(join(out, "table.md"), ["## 1. Reliability (style normal; scripts a, b, c, e, f, g)", "", ...t1, "", "## 2. Styles (scripts b, f, g)", "", ...t2, "",
  "## 3. New scripts h-m (style normal)", "", ...t3, "", "## 4. Tokens and cost", "", ...t4, ""].join("\n"));

for (const c of cells) {
  const g = pick(c, () => true).sort((a, b) => a.script.localeCompare(b.script) || a.style.localeCompare(b.style) || a.rep - b.rep);
  const head = g.map((x) => `- ${x.script}/${x.style}/r${x.rep} (${scripts[x.script].name}): ${x.m.says} voice replies, ${(x.m.words / (x.m.says || 1)).toFixed(1)} words each, ${x.m.deferrals} deferrals, ${x.m.multi} multi-topic, ${x.m.extraTools} extra tool calls, ${x.api_turns ?? "-"} model calls${x.j ? `; judge D1 ${x.j.d1} D2 ${x.j.d2 ?? "-"} D3 ${x.j.d3 ?? "-"} D5 ${x.j.d5} D8 ${x.j.d8 ?? "-"} D9 ${x.j.d9} CU ${x.j.cu ?? "-"} LT ${x.j.lt ?? "-"}; worst turn ${x.j.worst?.turn}: "${x.j.worst?.quote}" (${x.j.worst?.why}); ${x.j.comment}` : ""}`);
  const body = [`# ${c.model} / instructions ${c.instructions} / envelope ${c.variant}`, "", `Model id ${MODELS[c.model]}. Envelope variant ${c.variant}: ${JSON.stringify(variants[c.variant])}.`, "", "## Scores per run", "", ...head,
    ...g.flatMap((x) => [`## Script ${x.script} (${scripts[x.script].name}), style ${x.style}, repetition ${x.rep}`, "", transcript(x)])];
  writeFileSync(join(out, `${c.model}-${c.instructions}-${c.variant}.md`), body.join("\n"));
}
writeFileSync(join(out, "cost.json"), JSON.stringify({ conversations: runs.reduce((a, r) => a + r.cost_usd, 0), judge: runs.reduce((a, r) => a + (r.j?.cost_usd ?? 0), 0),
  usage: runs.reduce((u, r) => { for (const k in r.usage) u[k] = (u[k] ?? 0) + r.usage[k]; return u; }, {}) }, null, 1));
console.log(readFileSync(join(out, "table.md"), "utf8"));
