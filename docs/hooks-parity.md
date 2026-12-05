# Hooks : matrice de parité par harnais (HOOKS-PARITE)

**Établi le 04/12/2026** (plan `5ad54c48`, tâche `e9254d34`), **corrigé le 04/12** après revue :
la première version confondait les **notifications entrantes** du fil avec les **frontières que
l'adaptateur compose lui-même**. Un point n'est pas « impossible » parce qu'aucun événement ne
l'annonce : il est servi dès que l'adaptateur écrit lui-même la requête où le callback s'applique
(`turn/start`, `session/prompt`, la demande de permission).

## Prompt preemption candidate (05/12/2026)

The fake-only baseline `6769142d` actually reproduced the missing preemption in both
Codex and ACP: each selected pair ran one causal failure (the never-returning prompt
hook still held `send_turn` after two seconds) and one successful owned-future-drop
control. The callback had no release path. Parent proof `9c113f59` and separate native
exit receipt `a79b9f25` preserve that negative result; no real provider/account was used.
Cargo's stable fake binary path is feature-dependent: phase-specific artifacts were
reconciled separately (`08787ef0`), not described as an immutable fake bundle.

This candidate adds a fresh sticky watch signal for each accepted pre-dispatch
reservation. `interrupt` and `close` wake the pending callback; the existing state/seq
and dispatch gate remains authoritative for `Interrupted` versus `Closed`. No watch
borrow, state mutex or RPC/wire gate is held across the hook wait. Once `Writing`
begins, the existing owner and unknown-outcome rules are unchanged. The late Codex
model/image gate and consumption of first-turn contexts are unchanged.

**Source only, not yet validated:** the four measured baseline tests remain byte-exact;
the candidate also adds bounded close and already-published-stop witnesses. Positive
execution, full conformance, Clippy and CI still require separate validation. No new
hook capability is enabled: the five synchronous Codex/ACP points remain unported.
The near-simultaneous blocking reply versus interrupt race, real post-send abandonment /
ACP stdin backpressure, remote execution and the whole timing matrix remain separate
proof obligations in step `1df3179d`; this patch does not claim to resolve them.

## 0. Ce qu'est un « hook » ici, et les trois points du graphe

Le graphe du PO entre dans le contexte d'un agent par trois callbacks
(`backend/src/chat/agent_hooks.rs`) : `SkillActivationHook` (`before_tool`),
`PostToolUseRedirectHook` (`after_tool`), `CompactionNotifier` (`before_compaction`).
Le contrat expose en plus des points de **cycle de vie** (v7) : `session_start`,
`user_prompt_submit`, `before_stop`, `before_subagent_stop`, `notification`.

**Servi** signifie : le harnais appelle le callback, et sa réponse produit son effet au moment
prévu (contexte dans l'entrée du tour, tour bloqué sans requête, avis donné à l'utilisateur).
Une notification émise après le démarrage d'un appel, que rien n'acquitte, **n'est pas** un hook :
c'est une observation.

## 1. La matrice (état après ce lot)

| Point | `claude_code` | `natif` | `codex` | `acp` |
|---|---|---|---|---|
| `before_tool` | `PreToolUse`, avant exécution (block/inject/replace) | boucle : avant la politique | **non servi** — `item/started` est une annonce non acquittée ; l'approbation est une **permission** (sous-ensemble, allow/deny) | **non servi** — `tool_call` est une annonce ; `session/request_permission` est une **permission** |
| `after_tool` | `PostToolUse`, dans le tour | boucle | **non servi** — aucun canal intra-tour (`item/completed` annonce) | **non servi** — aucun canal intra-tour (`tool_call_update`) |
| `before_compaction` | `PreCompact` | boucle | **non servi** — `contextCompaction` annonce, sans canal d'instruction | **non servi** — ACP ne porte pas la compaction |
| `session_start` | `SessionStart` | harnais, avant le premier tour | **servi** — `session_start` à l'ouverture ; son contexte ouvre le premier `turn/start` | **servi** — idem, bloc texte de tête du premier `session/prompt` |
| `user_prompt_submit` | `UserPromptSubmit` | harnais, avant la requête | **servi** — avant `turn/start` ; `block` ⇒ `prompt_blocked` + `done { num_turns: 0 }`, **aucune** requête | **servi** — avant `session/prompt`, mêmes effets |
| `before_stop` | `Stop` | boucle | **non servi** — voir §4 (proposition : nouveau tour) | **non servi** |
| `before_subagent_stop` | `SubagentStop` | boucle | **non servi** — livraison des fils enfants NON VÉRIFIÉE | **non servi** — ACP sans sous-agent |
| `notification` | `Notification` | harnais | **servi** — une fois par demande de permission (`permission_prompt`), sans attente | **servi** — idem |

`Capabilities.hooks` reste `none` pour Codex et ACP : il ne gouverne plus que les trois points de
la **boucle outil/compaction**. Les points servis hors boucle sont déclarés par
`Capabilities.hook_points` (champ additif, absent ⇒ dérivé de `hooks`).

### D'où vient chaque verdict

- `natif` : `providers/native/mod.rs:793` (`in_protocol`) ; référence « un refus n'exécute pas » :
  `tests/native_harness.rs::a_denying_before_tool_stops_the_call_and_tells_the_model_why`
  (`mcp_calls(&log, "echo") == 0`, aucun `after_tool`).
- `claude_code` : `providers/claude_code/options.rs:117` ; relevé mesuré
  `tests/parity/claude-code-2.1.296/hooks-2026-10-18/RELEVE.md`.
- `codex` : `providers/codex/mod.rs:81` ; `item/started` avant l'approbation est **dans le
  transcript** `tests/transcripts/codex/0.130.0/sessions/command_approval.jsonl` (et
  `permission_refusee.jsonl` : `await_response expect {action: decline}`).
- `acp` : `providers/acp/mod.rs:46` ; `permission_session_deny.jsonl` : `tool_call` (pending) →
  `request_permission` → réponse → `tool_call_update` (`completed`/`failed`).

## 2. Le repli de l'hôte, et ce qu'il ne double pas

`HookFallback` (backend) ne joue **que** les trois points de la boucle : contexte de compétence une
fois par tour (perte par outil comptée dans le `hook_ledger`), conseil après le tour porté devant le
suivant (`system_hint`), remise à zéro du registre au signal de compaction. Aucun de ces gestes
n'est un `session_start`, un `user_prompt_submit` ni un `notification` : servir ces trois points
dans l'adaptateur ne crée donc **aucun doublon** avec B14. Inversement, `HookPlan` doit cesser de
lire `hooks == InProtocol` comme « le provider ne prend aucune table » : la table doit être remise
dès qu'un point est servi (voir §5, dépendance de pin).

## 3. Ce que les tests prouvent

- `src/testkit/conformance.rs::hors_tour` : `honored` et `points` **partitionnent** les huit
  points, la notice **ne contredit pas** la capacité (`serves_hook`), et aucun point joué pendant
  le tour n'est hors de `honored`. Un `before_tool` appelé à `item/started` rougit.
- `appel_outil_resultat` : hors `in_protocol`, aucun hook autour de l'outil ; en `in_protocol`, les
  deux sont appelés.
- `providers/{codex,acp}` lib : la notice nomme 5 limites et les 3 points servis.
- **Faux processus** (`tests/{codex,acp}_conformance.rs`) : prompt bloqué ⇒ le faux **n'a reçu aucun**
  `turn/start` / `session/prompt` et le flux finit `done { num_turns: 0 }` ; les contextes
  `session_start` puis `user_prompt_submit` forment l'entrée `["START-CTX", "go", "TURN-CTX"]` ;
  une demande de permission ⇒ `notification` appelée **une** fois, sans que le tour l'attende ;
  un prompt bloqué qui porte aussi un `system_message` garde l'ordre (`hook_system_message` puis
  `prompt_blocked` puis `done`) sur **le flux réservé**, et le créneau reste utilisable ensuite.
- **Frontières de tour**, sérialisées par un tri-état `Dispatch` (`Idle` / `Writing` / `Written`) et
  une **gate d'écriture** (`wire_gate`, jamais tenue à travers un hook) :
  un `interrupt` pendant `user_prompt_submit` termine le tour **sans aucun RPC** et rend le créneau ;
  pendant `Writing`, l'annulation est **différée à l'écriture** (le propriétaire envoie
  `turn/interrupt` / `session/cancel` **après** le tour) ; l'annulation est **liée au `seq` capturé**
  (jamais au tour courant relu plus tard) et reprend la gate, puis revérifie `seq` + tour actif +
  `Written` avant sa dernière écriture — un tour terminé ou un tour plus récent ne reçoit donc
  jamais l'annulation d'un autre. Le test d'ordre (interrupt pendant que la réponse `turn/start`
  est **différée**) exige que l'envoi soit **accepté**, que l'annulation existe **et** qu'elle
  suive le tour ; le second tour, lui, doit être un `done { Completed, is_error: false }` — un
  `done` d'erreur ou de timeout ne compte pas comme un tour réussi.
- **Ownership distinct du flux** : l'admission d'un tour est refusée tant que le propriétaire du
  dispatch n'a pas résolu (`owner_pending`), **même si le terminal du tour est déjà arrivé** — une
  réponse `turn/start` tardive (valide, malformée ou en timeout) ne peut donc ni s'appliquer à un
  tour plus récent, ni rejouer `START-CTX`. Le terminal ferme le flux ; seul le propriétaire rend le
  créneau, consomme le contexte (une fois, pour son `seq`) et, sur issue **indéterminée**, ferme la
  session (`dispatch_outcome_unknown`) quand plus aucun tour n'a pu être admis. La preuve ne repose
  pas sur une latence : le faux émet `turn/completed` **puis** une requête serveur (`fake/sync`) que
  le client n'acquitte qu'après avoir traité l'inbox dans l'ordre — le test attend cet acquittement
  avant d'exiger `TurnInProgress`. Sans `owner_pending`, le créneau serait déjà libre à cet instant.
- **Ce que le test ACP ne prouve pas** : son `send_turn` rend la main dès que `session/prompt` est
  **écrit**, donc « réponse différée » n'est pas « écriture abandonnée ». Le test ACP vérifie qu'une
  réponse **en attente** tient le créneau et que le tour suivant démarre propre, sans rejouer le
  contexte ; l'abandon pendant l'écriture demanderait une contre-pression sur stdin (non construit). Un `send_turn` **abandonné** ne libère pas le créneau : ni après l'écriture, ni
  pendant une réponse `turn/start` **différée** (le faux annonce `turn/started`, retient sa réponse
  sur un fichier-sentinelle) — un second `send_turn` reste `TurnInProgress` et n'ouvre pas un second
  tour ; seul le terminal du tour réel libère. Une issue **indéterminée** du dispatch (timeout,
  lecteur mort, écriture partielle) **ferme la session** avec `provider_notice
  { dispatch_outcome_unknown }` au lieu de réadmettre un tour sur un créneau inconnu ; un refus
  prouvé (erreur JSON-RPC) ou une requête jamais écrite libère le créneau.
- **Contextes** : `session_start` / prompt système / contexte de prompt sont **clonés** à la
  décision et consommés **exactement une fois par tour, à l'écriture**, indépendamment de qui a
  appris l'id (le test où le faux annonce `turn/started` **avant** de répondre, et où le tour se
  termine avant la réponse, vérifie que l'entrée du tour suivant ne porte plus `START-CTX`).

## 4. Ce qui n'est pas prouvé, et les limites restantes

1. Aucun `codex app-server` réel ici (`codex` installé 0.38.0, sans `app-server`) : la colonne Codex
   est lue du README/`schema` à `rust-v0.130.0` et jouée par `fake_codex`, qui **rejoue** un
   transcript. Ce qui est prouvé est l'ordre et le contenu des requêtes **que nous émettons**.
2. ACP est prouvé contre `fake_acp` et les snapshots de schéma.
3. `before_stop` : **non servi par choix explicite**. `turn/completed` / `stopReason` arrivent une
   fois le tour fini ; honorer un `block` demanderait d'**ouvrir un nouveau tour** avec
   `Stop hook feedback:\n<reason>` en entrée, sous `STOP_HOOK_BLOCK_CAP`. C'est faisable côté
   hôte, mais cela change le modèle « un `send_turn` = un tour » (identifiants, usage, interruption
   au milieu d'une chaîne) : **proposition soumise**, pas implémentée.
4. `turn/steer` (injection intra-tour après `item/completed`) : ni implémenté ni mesuré ; mutation
   du préfixe au milieu d'un tour — décision d'architecture.
5. `before_tool` / `after_tool` / `before_compaction` restent hors de portée des deux protocoles :
   seule une permission (sous-ensemble, allow/deny) existe avant exécution, et elle ne remplace pas
   un hook.

## 5. Effet côté backend (fait dans ce lot, sans changement de pin)

Le backend ne décide plus la remise de la table par **type de provider** :
`provider_takes_hooks(local)` remet `SessionSpec::hooks` à toute session **locale**, et le provider
annonce point par point ce qu'il ignore. `HookPlan` garde la porte de la **boucle** sur la capacité
(`hooks == in_protocol`) : Codex et ACP y sont `Host`, donc `HookFallback` est construit et joue
exactement les trois points de boucle — aucun doublon avec les trois points servis par l'adaptateur.
Le chemin runner reste sans repli (non promis). Aucun pin nexus n'est requis : la décision ne lit que
`Capabilities::hooks`, déjà présent dans la révision épinglée. Lire `hook_points` dans le backend
(pour affiner `degraded_features`) reste une suite **pin-gated**, quand la révision publiée portera
le champ.
