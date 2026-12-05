# Hooks : matrice de parité par harnais (HOOKS-PARITE)

**Établi le 04/12/2026** (plan `5ad54c48`, tâche `e9254d34`), **corrigé le 04/12** après revue :
la première version confondait les **notifications entrantes** du fil avec les **frontières que
l'adaptateur compose lui-même**. Un point n'est pas « impossible » parce qu'aucun événement ne
l'annonce : il est servi dès que l'adaptateur écrit lui-même la requête où le callback s'applique
(`turn/start`, `session/prompt`, la demande de permission).

## Préemption du prompt — mesure locale du 05/12/2026

Le témoin fake-only `6769142d` a réellement reproduit le défaut dans Codex **et** ACP :
chaque paire sélectionnée a produit un échec causal (le hook qui ne répond jamais
retenait encore `send_turn` après deux secondes) et un contrôle d'abandon de future
réussi. Le callback n'avait aucun chemin de libération. La preuve `9c113f59` et le
reçu natif séparé `a79b9f25` conservent ce négatif ; aucun provider réel n'a été appelé.
Les quatre fonctions de test sont conservées octet pour octet dans le correctif.

Le source `d31382aa7234b17730cf83cce1f465d96b29d4eb` (arbre `77276dd2`) crée un signal
watch sticky **neuf par réservation prédispatch/seq**. `interrupt` et `close` réveillent
le callback en attente ; la gate d'état/seq existante reste l'autorité pour choisir
`Interrupted` ou `Closed`. Aucun emprunt watch, mutex d'état ou verrou RPC n'est gardé
pendant l'attente du hook. Après le début de `Writing`, ownership et règles d'issue
inconnue ne changent pas ; la gate tardive modèle/images Codex et la consommation
du contexte de premier tour sont inchangées.

### Résultats effectivement mesurés sur ce source, pas un total CI

Six commandes Cargo0, dans une enveloppe HOME/CODEX_HOME/XDG temporaire fermée avec
CLI gardiens et faux exécutables Cargo explicites. Le pilote natif a terminé avec0
(reçu séparé), les six groupes créés ont disparu naturellement sans signal, et les
14 empreintes source/contrôles et le lock sont restés identiques.

| Phase | Passés | Échecs | Ignorés | Filtrés |
|---|---:|---:|---:|---:|
| Codex focalisé : interruption, abandon, fermeture | 3 | 0 | 0 | 43 |
| ACP focalisé : interruption, abandon, fermeture | 3 | 0 | 0 | 48 |
| Signal sticky déjà publié, deux unités | 2 | 0 | 0 | 1277 |
| Codex conformance entière | 46 | 0 | 0 | 0 |
| ACP conformance entière | 51 | 0 | 0 | 0 |
| Bibliothèque SDK, toutes features | 1277 | 0 | 2 | 0 |

Ces phases **se recouvrent** : ne pas additionner leurs compteurs en un total unique.
Les deux ignorés historiques sont conservés par nom :
`cli_download::tests::test_check_latest_npm_version_network` et
`message_parser::tests::test_reparsing_own_output_should_preserve_all_blocks`.
Les trois premières cohortes ont réellement compilé cette copie privée ; les trois
suivantes ont réutilisé les mêmes harness par hash, pas une compilation revendiquée
à tort. Dix copies exclusives immédiates des harness/fakes sont conservées par phase
avant toute reconstruction liée aux features : **ce n'est pas un bundle immuable**.

Preuve positive : `2a3a426525abaaf632200d5b283c6caf0595b5852d9f208480b2b111d310f0a4` ;
reçu natif : `dbd4f9dbb2a96f318308eebf027cf6421277751a38da9da939d3fe072c90acdd`.
Le catalogue exact et les journaux liés sont gardés avec ce relevé dans le suivi
HOOKS-PARITE, tâche `e9254d34-99da-41ac-8b8d-cfa72ba14791`, étape
`1df3179d-dce1-4f43-af82-d9869eb653b3`.

### Commandes Cargo du relevé

Les commandes ci-dessous sont les argv exécutés **par le pilote dans son enveloppe
fermée** (lock approuvé, offline, Rust1.95, deux jobs). Elles ne remplacent ni les
contrôles de source/slot/quarantaine ni l'archivage des artefacts par phase.

```sh
prompt_cases=(
  an_interrupt_preempts_a_prompt_hook_that_never_returns
  dropping_send_turn_during_a_never_returning_hook_releases_the_slot
  closing_a_session_preempts_a_prompt_hook_that_never_returns
)
cargo test -p nexus-claude --locked --offline --features testkit,provider-codex \
  --test codex_conformance -- "${prompt_cases[@]}" --exact --show-output --test-threads=1
cargo test -p nexus-claude --locked --offline --features testkit,provider-acp \
  --test acp_conformance -- "${prompt_cases[@]}" --exact --show-output --test-threads=1
cargo test -p nexus-claude --locked --offline --all-features --lib -- \
  providers::codex::session::prompt_stop_tests::a_stop_published_before_waiting_is_not_lost \
  providers::acp::session::prompt_stop_tests::a_stop_published_before_waiting_is_not_lost \
  --exact --show-output --test-threads=1
cargo test -p nexus-claude --locked --offline --features testkit,provider-codex --test codex_conformance
cargo test -p nexus-claude --locked --offline --features testkit,provider-acp --test acp_conformance
cargo test -p nexus-claude --locked --offline --all-features --lib
```

La mesure est **locale et fake-only** : elle ne remplace pas fmt/Clippy/docs stricts,
index/drift de diagrammes, hook de publication ni une CI au head publié exact.
Aucune nouvelle capacité n'est activée : les cinq points synchrones Codex/ACP restent
non portés. La course réponse bloquante contre interruption quasi simultanée,
l'abandon réel post-send / contrepression stdin ACP, l'exécution distante et toute la
matrice de timing restent des obligations distinctes de l'étape `1df3179d`. Aucun
tour de modèle, compte, image, SSH ou parité globale n'est attesté par ce relevé.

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
| `after_tool` | `PostToolUse`, dans le tour | boucle | **non servi** — `item/completed` observé, sans réinjection intra-tour portée | **non servi** — `tool_call_update` observé, sans callback synchrone porté |
| `before_compaction` | `PreCompact` | boucle | **non servi** — `contextCompaction` observé, callback d'instruction non porté | **non servi** — aucune compaction portée par l'adaptateur |
| `session_start` | `SessionStart` | harnais, avant le premier tour | **servi** — `session_start` à l'ouverture ; son contexte ouvre le premier `turn/start` | **servi** — idem, bloc texte de tête du premier `session/prompt` |
| `user_prompt_submit` | `UserPromptSubmit` | harnais, avant la requête | **servi** — avant `turn/start` ; `block` ⇒ `prompt_blocked` + `done { num_turns: 0 }`, **aucune** requête | **servi** — avant `session/prompt`, mêmes effets |
| `before_stop` | `Stop` | boucle | **non servi** — voir §4 (proposition : nouveau tour) | **non servi** |
| `before_subagent_stop` | `SubagentStop` | boucle | **non servi** — livraison des fils enfants NON VÉRIFIÉE | **non servi** — aucun sous-agent livré par l'adaptateur |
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

1. Les tests de hooks décrits ici utilisent `fake_codex`, qui **rejoue** des transcripts issus
   du README/`schema` à `rust-v0.130.0` ; aucun tour de modèle `codex app-server` réel n'y est
   exécuté. La mention « CLI 0.38.0 sans `app-server` » venait du relevé d'origine de
   `tests/codex_conformance.rs`, pas d'une mesure de l'hôte actuel. Les mesures locales
   séparées de la CLI 0.162.1 ne transforment pas ces tests de hooks en essais d'un provider
   réel. Ce qui est prouvé ici est l'ordre et le contenu des requêtes **que notre adaptateur émet**.
2. ACP est prouvé contre `fake_acp` et les snapshots de schéma.
3. `before_stop` : **non servi par choix explicite**. `turn/completed` / `stopReason` arrivent une
   fois le tour fini ; honorer un `block` demanderait d'**ouvrir un nouveau tour** avec
   `Stop hook feedback:\n<reason>` en entrée, sous `STOP_HOOK_BLOCK_CAP`. C'est faisable côté
   hôte, mais cela change le modèle « un `send_turn` = un tour » (identifiants, usage, interruption
   au milieu d'une chaîne) : **proposition soumise**, pas implémentée.
4. `turn/steer` (injection intra-tour après `item/completed`) : ni implémenté ni mesuré ; mutation
   du préfixe au milieu d'un tour — décision d'architecture.
5. `before_tool` / `after_tool` / `before_compaction` ne sont pas portés par nos adaptateurs
   Codex/ACP et leur surface actuelle. Une demande de permission (sous-ensemble, allow/deny)
   ne remplace pas un hook synchrone. Cela ne démontre ni une impossibilité des protocoles ni
   une limite intrinsèque du modèle : un autre portage demande une frontière composée,
   une décision d'architecture et des mesures propres.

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
