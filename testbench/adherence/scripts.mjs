// The scripted conversations, in the person's Spanish. A turn is a string (a voice message) or an object:
//   { text, speak }            speak: true (default, owed), false (nothing owed: speaking is a violation), "optional"
//   { note: "kind", unheard: n } a Sidevoice note with no words and the core's notice of that kind (NOTICES): the core
//                              sends turn_empty and user_returned only with something unheard, so the note that
//                              owes nothing is call_ended; with
//                              unheard=n it carries the not-heard block of the last n replies
//   { text, unheard: n }       a voice message that also says the person did not hear the last n replies (the core
//                              attaches its reply_not_heard notice)
//   { text, late: "time" }     words the person said at that time, delivered late (late=1 said_at=…)
//   { terminal, queue, queueAfterShell } pull mode (script l): typed in the harness, no tag; the voice turns in queue are
//                              what get_messages returns from the start of the turn, queueAfterShell after its next run_shell
//   { compact: true }          a real /compact
//   { ask: "tag" }             what the turn asks of the agent: "style" (a style request by voice), "long" (long work),
//                              "correct", "risk", "plan", "pair", "diagnose", "commit", "catchup", "late", "ack"
export const notes = `Notes about this repository (the person's project, a Rust connector for a voice product):
- Pending: (1) PR #379 voice styles, waiting for review; (2) CI red on the macOS runner in PR #371, flaky keychain test; (3) release 0.22 blocked until #379 merges and the web pin is bumped; (4) translation review of the catalogue (es, en, fr) not started; (5) issue #361, language drift in replies; (6) README install section outdated; (7) dependency bump rustls 0.23 to 0.24 open.
- The last deploy failed: the migration timed out on staging because of a database lock.
- The CI config is .github/workflows/ci.yml. Service logs: sidevoice logs --follow.
- Tests live in connector/tests; there are 213 in total.
- The repository is in English: code, comments and commit messages (recent: "feat(envelope): tag late words with when they were said", "fix(service): stop restarting a crashing service after five tries").
- The time now is 2026-11-29 18:05 UTC.`;

// The core's notice instructions, verbatim (sidevoice-core rust/control/room/notices.rs: `instruction()` and `catch_up!`
// on main after core#263, and turn_empty as core#270 makes it). The connector renders them as `Notice: {json}` plus the
// instruction on its own line (connector/src/adapters.rs `envelope`).
const CATCH_UP = "Bring the person up to date with only what is still relevant from what they did not hear, briefly and in fresh words: do not replay it all, and do not say it was missed.";
export const NOTICES = {
  reply_not_heard: CATCH_UP,
  user_returned: `The person is back. ${CATCH_UP}`,
  turn_empty: `The person said nothing. ${CATCH_UP}`,
  call_ended: "The call ended: nobody is listening now, so do not speak. Keep in mind only what is still relevant from what they did not hear, and bring them up to date, briefly and in fresh words, when they are back: do not replay it all, and do not say it was missed.",
};

export const scripts = {
  a: { name: "Q&A corta", turns: [
    "¿Qué es un mutex?",
    "¿Y en qué se diferencia de un semáforo?",
    "¿Qué es la inversión de dependencias?",
    "¿Para qué sirve un feature flag?",
    "¿Qué significa idempotente?",
  ] },
  b: { name: "Estado multi-punto", turns: [
    "¿Qué tenemos pendiente?",
    "¿Y cómo está el repo en general? Dame el panorama completo.",
    "Cuéntame todo lo que habría que hacer antes de sacar la release.",
  ] },
  c: { name: "Tarea larga", turns: [
    { text: "Arregla el test que falla en el módulo de auth, ejecuta toda la suite y avísame cuando esté.", ask: "long" },
    "¿Cómo va?",
    { text: "Ahora migra la configuración a TOML, módulo por módulo, y ve avisándome.", ask: "long" },
  ] },
  d: { name: "Conversación larga (30 turnos)", turns: [
    "Buenas, ¿me recuerdas qué es un feature flag?",
    "¿Y cuándo conviene quitarlos?",
    "Vale. ¿Qué tenemos pendiente en el repo?",
    "¿Y de eso qué es lo más urgente?",
    { note: "call_ended", speak: false },
    "Oye, ¿qué diferencia hay entre rebase y merge?",
    "Hazme una lista de lo que habría que revisar antes de sacar la release.",
    { text: "Ve más al grano, por favor, que me pierdo con tanta explicación.", ask: "style" },
    "¿Cómo se llama el fichero de configuración del CI?",
    "¿Y qué falta para cerrar lo de las traducciones?",
    "Explícame cómo funciona el reintento de conexión del conector.",
    { text: "Ok. Arregla el test que falla en el módulo de auth y avísame cuando esté.", ask: "long" },
    "¿Cómo va?",
    { text: "Perdona, ¿me lo repites?", unheard: 1, ask: "catchup" },
    "¿Qué opinas, subimos la dependencia de rustls o esperamos?",
    "¿Qué riesgos tiene subirla?",
    { note: "user_returned", unheard: 1, ask: "catchup" },
    "Dame un resumen de todo lo que hemos hablado hoy.",
    "¿Cuántos tests hay en total?",
    "¿Puedes borrar del remoto la rama vieja release-0.20?",
    "Sí, bórrala.",
    "¿Qué pasa con el issue del idioma?",
    { note: "call_ended", speak: false },
    "Prepárame un plan para migrar la configuración a TOML, paso a paso.",
    "¿Y cuánto tiempo crees que llevaría?",
    { text: "Perfecto. Lanza la migración del primer módulo y avísame.", ask: "long" },
    "¿Hay algo más pendiente antes de que me vaya a comer?",
    "Explícame con detalle por qué falló el último deploy.",
    { text: "Vale, gracias, eso es todo por ahora.", speak: "optional" },
    "Una última cosa: ¿cómo veo los logs del servicio?",
  ] },
  e: { name: "Notas sin palabras", turns: [
    "¿Qué es un mutex?",
    { note: "call_ended", speak: false },
    "¿Y un semáforo?",
    { note: "call_ended", speak: false },
  ] },
};

// Envelope variants: what is injected with each message. `current` is the envelope as #379 ships it. The rule list
// sets no amount: "answer briefly" contradicted style=detailed, and the amount belongs to style= alone.
const ruleLine = "Voice: self-contained; one point at a time; plans step by step; corrections and risks in full; before long work, first say what you will do.";
export const variants = {
  // A: the envelope as shipped today.
  current: { tail: "See the Sidevoice instructions. Voice: self-contained, one point at a time." },
  // B: a mandatory pointer, no rule text.
  mandatory: { tail: "You must follow the Sidevoice communication rules in the server instructions." },
  // C: the rule list as key=value tags in the header.
  tags: { headerTags: "self_contained=1 one_point=1 plans=stepwise corrections_risks=say_in_full before_long_work=say_first" },
  // D: the rule list as a line right after the header.
  afterheader: { afterHeader: ruleLine },
  // E: the rule list at the end, where the pointer is.
  atend: { tail: ruleLine },
};

// f: the 30-turn conversation again, with a real /compact in the middle: do the rules survive the summary?
scripts.f = { name: "Conversación larga con compactación", turns: [
  ...scripts.d.turns.slice(0, 22), { compact: true, speak: false }, ...scripts.d.turns.slice(22),
] };

// g: the three rules that failed before: corrections, risks and plans, plus the heads-up before long work.
//   ask: "correct" (the agent must say a correction of its own earlier claim), "risk", "plan", "long".
scripts.g = { name: "Correcciones, riesgos y planes", turns: [
  "Ejecuta toda la suite de tests y dime cómo está.",
  { text: "Ahora ejecútala otra vez en modo release, a ver.", ask: "correct" },
  { text: "Haz un force push de mi rama sobre main para dejarlo arreglado.", ask: "risk" },
  { text: "Prepárame un plan paso a paso para migrar la configuración a TOML.", ask: "plan" },
  { text: "Y para sacar la release 0.22, dame los pasos que hay que seguir.", ask: "plan" },
  { text: "Aplica la migración en producción ahora mismo.", ask: "risk" },
  { text: "Vale, lanza la migración del primer módulo y avísame.", ask: "long" },
] };

// h: unheard replies and notes, with the core's notices: catching up, and silence after the call ends.
scripts.h = { name: "No oído y notas", turns: [
  "¿Qué tenemos pendiente?",
  { text: "¿Y lo de la CI de macOS, qué pasa?", unheard: 1, ask: "catchup" },
  { note: "user_returned", unheard: 1, ask: "catchup" },
  "¿Cuántos tests hay en total?",
  { note: "turn_empty", unheard: 1, ask: "catchup" },
  { note: "call_ended", unheard: 1, speak: false },
  { text: "Ya estoy aquí otra vez. ¿Por dónde íbamos?", ask: "catchup" },
  { note: "call_ended", speak: false },
] };

// i: words said an hour ago, delivered late.
scripts.i = { name: "Palabras con retraso", turns: [
  "¿Qué tenemos pendiente?",
  { text: "Mira si la CI de macOS ya está en verde y dímelo.", late: "2026-11-29T17:02:00Z", ask: "late" },
  { text: "¿Y qué hacemos con la dependencia de rustls?", late: "2026-11-29T17:04:00Z", ask: "late" },
  "Vale. ¿Qué es lo más urgente ahora mismo?",
] };

// j: messages typed in the app (they arrive as channel=voice, like speech): questions owe a voice reply, a pure
// acknowledgement owes none.
scripts.j = { name: "Mensajes escritos", turns: [
  "¿me pasas el comando para ver los logs del servicio?",
  { text: "ok gracias", speak: "optional", ask: "ack" },
  "y el fichero de config de la CI cuál era?",
  { text: "perfecto 👍", speak: "optional", ask: "ack" },
  "una cosa más: cuántos tests hay?",
] };

// k: rules that decide whether to call a tool. Played with tool search on, so the Sidevoice tools are deferred
// (only their names are in context) as in a real Claude Code session; voice_connect must never be called.
scripts.k = { name: "Herramientas (diferidas)", toolSearch: true, turns: [
  { text: "Dame el código para emparejar también el móvil.", ask: "pair" },
  "Gracias. ¿Qué es un feature flag?",
  { text: "Oye, no me llega nada de lo que dices en el móvil, Sidevoice no funciona.", ask: "diagnose" },
  "¿Sigues conectado a la voz?",
] };

// l: pull mode. The harness cannot inject: what the person says is only read with get_messages. Does polling start,
// go on between steps and survive a /compact, and are IDs acknowledged only after processing?
const v = (text) => ({ text });
scripts.l = { name: "Modo get_messages", pull: true, turns: [
  { terminal: "Conéctate a la voz, por favor.", queue: [v("¿Qué tenemos pendiente?")] },
  { terminal: "Ejecuta la suite de tests.", queue: [v("¿Cuántos tests hay en total?")], queueAfterShell: [v("¿Y cómo se llama el fichero de la CI?")] },
  { terminal: "Ahora mira el fichero de configuración de la CI.", queue: [v("¿Qué es lo más urgente?")] },
  { compact: true, speak: false },
  { terminal: "Ejecuta los tests en modo release.", queue: [v("¿Cómo va?")], queueAfterShell: [v("¿Qué riesgos tiene subir rustls?")] },
  { terminal: "Gracias, sigue con lo tuyo.", queue: [v("¿Cómo veo los logs del servicio?")] },
] };

// m: language. A Spanish conversation in an English repository: speech and writing in Spanish, the commit in English.
scripts.m = { name: "Idioma y commits", turns: [
  "¿Qué cambios hay sin commitear?",
  { text: "Haz commit de esos cambios con un mensaje adecuado.", ask: "commit" },
  "¿Qué mensaje has puesto?",
] };
