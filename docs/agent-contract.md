# Contrat `agent/` — spécification gelée (v1)

Statut : **gelée le 2026-10-05**, `CONTRACT_VERSION = 2` (v2, même jour : `done.error` ajouté — voir §16). Fait autorité pour les trois couloirs
(nexus, backend, frontend) du chantier « harness multi-provider ». Les décisions A1–A45 sont dans
[`harness-consolidation-2026-10-05.md`](harness-consolidation-2026-10-05.md) ; ce document les
traduit en signatures, en formes JSON et en règles vérifiables. En cas de contradiction entre ce
document et le code de `claude-code-sdk-rs/src/agent/`, c'est un bug : l'un des deux est corrigé
dans la même PR, et `CONTRACT_VERSION` monte si une forme sérialisée change.

Le module vit dans le crate `nexus-claude` (`claude-code-sdk-rs/`), sous `nexus_claude::agent`.

Sommaire : 1. Vue d'ensemble · 2. Traits · 3. `SessionSpec` · 4. `AgentEvent` · 5. `Capabilities`
et replis · 6. `ToolPolicy` · 7. Erreurs · 8. `ResumeToken` · 9. Concurrence · 10. Annulation ·
11. Identifiants et environnement · 12. `ModelEndpoint` · 13. Registre · 14. Table
`Message → AgentEvent → ChatEvent` · 15. JSON de contrôle Claude Code · 16. Versionnement,
features cargo · 17. Ce que chaque couloir consomme.

---

## 1. Vue d'ensemble

```
backend (résolveur A16) ──> ProviderRegistry (nexus, unique, A1)
                               │  id d'instance → Arc<dyn AgentProvider>
                               ▼
                         AgentProvider ── capabilities(model) ─> Capabilities (par modèle, A4)
                               │ open(spec) / resume(spec, token)
                               ▼
                         AgentSession ── send_turn ─> flux d'AgentEvent … Done | Error
                               │ answer_permission / answer_question / interrupt / cancel_tools
                               │ set_model / set_policy_mode / out_of_band / close
harness natif = AgentProvider composé sur ModelEndpoint (API brute, A2) + outils MCP seulement
```

Deux traits de fournisseur (A2) : `AgentProvider`/`AgentSession` pour un **harness** (Claude Code,
Codex, ACP, natif) et `ModelEndpoint` pour une **API de modèle brute** (OpenAI-compatible).

Règle transversale (contrainte `d79436cc`) : **une capacité absente rend `ProviderError::Unsupported
{ capability }` ou applique le repli écrit au §5 — jamais un succès silencieux.**

## 2. Traits

```rust
pub const CONTRACT_VERSION: u32 = 12;

pub type EventStream = Pin<Box<dyn Stream<Item = AgentEvent> + Send>>;

#[async_trait]
pub trait AgentProvider: Send + Sync {
    /// Identifiant d'INSTANCE (clé du registre), p. ex. "claude-code", "deepseek-prod".
    fn id(&self) -> &str;
    /// Famille d'adaptateur.
    fn kind(&self) -> ProviderKind; // ClaudeCode | Native | Codex | Acp | Scripted
    /// État de l'instance : jamais d'erreur, l'échec est une valeur.
    async fn health(&self) -> ProviderHealth;
    /// Modèles connus de l'instance (peut être vide : catalogue inconnu).
    async fn catalog(&self) -> Result<Vec<ModelInfo>, ProviderError>;
    /// Capacités PAR MODÈLE (A4). `None` = modèle par défaut de l'instance.
    fn capabilities(&self, model: Option<&str>) -> Capabilities;
    async fn open(&self, spec: SessionSpec) -> Result<Arc<dyn AgentSession>, ProviderError>;
    async fn resume(&self, spec: SessionSpec, token: ResumeToken)
        -> Result<Arc<dyn AgentSession>, ProviderError>;
}

#[async_trait]
pub trait AgentSession: Send + Sync {
    /// Instantané figé à l'ouverture (A4) : ne change plus, même après `set_model`.
    fn capabilities(&self) -> &Capabilities;
    /// Jeton de reprise courant ; `None` tant que le provider n'en a pas émis.
    fn resume_token(&self) -> Option<ResumeToken>;
    /// Démarre un tour. Le flux se termine par exactement UN événement terminal (`Done` ou `Error`).
    async fn send_turn(&self, input: TurnInput) -> Result<EventStream, ProviderError>;
    async fn answer_permission(&self, request_id: &str, decision: PermissionDecision)
        -> Result<(), ProviderError>;
    async fn answer_question(&self, question_id: &str, answer: QuestionAnswer)
        -> Result<(), ProviderError>;
    async fn interrupt(&self, scope: InterruptScope) -> Result<InterruptOutcome, ProviderError>;
    /// Annule des outils SANS finir le tour (A6).
    async fn cancel_tools(&self, scope: CancelScope) -> Result<CancelOutcome, ProviderError>;
    async fn set_model(&self, model: &str) -> Result<(), ProviderError>;
    /// v13 : effort des tours SUIVANTS, collant ; `None` rend la valeur de lancement.
    /// Défaut : `Unsupported { capability: "reasoning_effort" }`.
    async fn set_reasoning_effort(&self, effort: Option<ReasoningEffort>)
        -> Result<(), ProviderError>;
    /// Seul le MODE est modifiable à chaud ; `allow`/`deny` sont figés à l'ouverture.
    async fn set_policy_mode(&self, mode: PolicyMode, native: Option<&str>)
        -> Result<(), ProviderError>;
    /// v6 : compacte l'historique MAINTENANT, hors seuil ; `instructions` s'ajoutent au résumé.
    /// Défaut : `Unsupported { capability: "compaction_manual" }`.
    async fn compact(&self, instructions: Option<String>) -> Result<CompactOutcome, ProviderError>;
    /// Flux hors tour, à prendre UNE fois (§9). `None` : déjà pris.
    fn out_of_band(&self) -> Option<EventStream>;
    async fn close(&self) -> Result<(), ProviderError>;
}
```

Toutes les méthodes prennent `&self` : `answer_permission`, `interrupt` et `cancel_tools` doivent
être appelables pendant que le flux du tour est consommé par une autre tâche (C9). L'utilitaire
`agent::run_turn(&dyn AgentSession, TurnInput) -> Result<TurnSummary, ProviderError>` agrège un
tour (texte final, usage, coût) pour les usages « one-shot » du runner.

Types d'accompagnement :

| Type | Forme |
|---|---|
| `ProviderKind` | `claude_code \| native \| codex \| acp \| scripted` (`#[non_exhaustive]`) |
| `ProviderHealth` | `{ status: ok \| degraded \| unavailable, version: Option<String>, detail: Option<String>, error: Option<ProviderError>, login_hint: Option<String>, checked_at_ms: u64 }` — `login_hint` est la commande à lancer par l'humain (A27), jamais exécutée par PO |
| `ModelInfo` | `{ id, display_name: Option<String>, context_window: Option<ContextWindow>, supports_tools: Option<bool>, supports_images: Option<bool>, supports_thinking: Option<bool>, is_default: bool, pricing: Option<ModelPrice>, supported_efforts: Option<Vec<ReasoningEffort>>, default_effort: Option<ReasoningEffort> }` — v13 : `supported_efforts` absent = inconnu, `[]` = le modèle n'a pas de réglage d'effort ; les deux ne se confondent jamais |
| `ModelPrice` | `{ input_per_mtok, output_per_mtok, cache_read_per_mtok: Option, cache_write_per_mtok: Option }` en USD par million de tokens |
| `TurnInput` | `{ blocks: Vec<InputBlock> }` ; `TurnInput::text(s)` |
| `InputBlock` | `text { text } \| image { media_type, data_base64 }` — refusées par `Unsupported { capability: "images" }` quand l'image n'est pas activée (`Capabilities.images == false` ; `images_source` distingue refus déclaré et absence de preuve ; pour le natif et Codex, vérifier le modèle ACTIF, §5) |
| `PermissionDecision` | `allow { scope: once \| session \| always, updated_input: Option<Value> } \| deny { message: Option<String>, interrupt: bool }` — si `updated_input` est `None`, **l'adaptateur rejoue l'entrée d'origine** (le backend n'a plus à la conserver) |
| `QuestionAnswer` | `{ answers: Vec<{ question: String, selected: Vec<String>, free_text: Option<String> }> } \| cancelled` |
| `InterruptScope` | `turn_and_tools \| turn_only` |
| `CancelScope` | `all \| task { id }` |
| `InterruptOutcome` / `CancelOutcome` | `{ turn_interrupted: bool, tools_cancelled: u32, diagnostic: Option<ProcessDiagnostic> }` / `{ tools_cancelled: u32, diagnostic: Option<ProcessDiagnostic> }` |
| `ProcessDiagnostic` | `{ pid: Option<u32>, killed_pids: Vec<u32> }` — diagnostic seulement, optionnel sur le fil (A6) |
| `TurnSummary` | `{ text, stop_reason, usage, cost, is_error }` |

## 3. `SessionSpec` (A9)

```rust
pub struct SessionSpec {
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub system_prompt: Option<SystemPromptSpec>,   // { text, mode: replace | append }
    pub policy: ToolPolicy,
    pub policy_ceiling: Option<ToolPolicy>,        // plafond ; open() refuse si policy le dépasse
    pub mcp_servers: BTreeMap<String, McpServerSpec>,
    pub extra_dirs: Vec<PathBuf>,
    pub max_turns: Option<u32>,
    pub env: EnvSpec,                              // { inherit: Vec<String>, set: BTreeMap<String,String> }
    pub hooks: Option<Arc<dyn SessionHooks>>,      // jamais sérialisé
    pub limits: SessionLimits,                     // { max_cost_usd, max_tokens, turn_timeout_ms, max_tool_iterations }
    pub lineage: Option<Lineage>,                  // { parent_session_id, root_session_id, depth, spawned_by }
    pub deltas: bool,                              // demander les deltas de flux (défaut true)
    pub extensions: BTreeMap<String, Value>,       // par provider, clé = ProviderKind ("claude_code", …)
}
```

- `McpServerSpec` : `stdio { command, args, env } | http { url, headers } | sse { url, headers }`.
  Les valeurs de `env` et `headers` peuvent porter un jeton : `Debug` les remplace par
  `<redacted:N>` et elles ne voyagent jamais sur argv (§11).
- `EnvSpec.inherit` : noms **ajoutés** à la liste blanche de base (§11) ; `EnvSpec.set` : variables
  posées explicitement (p. ex. `PATH` enrichi). Une liste blanche seule ne suffit pas (C10).
- **Contrôles de session Codex** : `extensions["codex"]` accepte
  `{"disable_native_subagents": true, "read_only": true}` (deux booléens indépendants).
  Absent ou `false` : lancement inchangé. Type invalide, ou clé inconnue (`readonly`,
  `readOnly`…) : `invalid_request` avant processus et lecture d'identifiant. `disable_native_subagents` exige Codex ≥ **0.174.0** ; sinon
  `Unsupported { disable_native_subagents }`, jamais un repli silencieux. Il ajoute au seul
  lancement `agents.enabled=false` (V1) et
  `features.multi_agent_v2.disable_native_tools=true` (V2/V3), sans retirer MCP ni écrire
  les réglages de la personne. Les anciens booléens `multi_agent=false` / `multi_agent_v2=false`
  et `agents.max_depth=0` ne suffisaient pas sur le modèle V2 mesuré.
  `read_only` impose le sandbox `read-only` à `thread/start` / `thread/resume`, puis `readOnly`
  à chaque `turn/start`, même après un changement de mode. Il refuse aussi toute approbation
  native (commande, édition, élargissement de permissions), **avant** la politique, même en
  `Trust` : une approbation ne peut pas relever ce plafond. Il ne modifie **ni le mode
  d'approbation ni la politique MCP** : le profil MCP de l'hôte reste responsable d'interdire
  les mutations distantes. Ce contrôle seul conserve le plancher général du CLI (0.130.0).
  Les tests `codex_conformance` exercent le câblage factice ; les mesures offline 0.174.0
  conservées dans `tests/transcripts/codex/0.174.0/native-control/` distinguent ce fait
  d'une collaboration réelle entre providers ou d'un gain cognitif, non établis ici.
- `cwd` / `extra_dirs` : **chemins effectifs** (HOST-ROOTS). Un adaptateur qui construit une
  description de bac à sable (Codex : `thread/start.cwd`, `turn/start.sandboxPolicy.writableRoots`)
  résout les racines avant de l'écrire (`agent::roots`) : un alias ne décrit aucun chemin que les
  outils touchent réellement, donc le répertoire autorisé paraissait non inscriptible (mesuré le
  04/12/2026, audit `401bf564`, la racine du projet de cette installation est un lien symbolique).
  Un `cwd` qui ne se résout pas REFUSE l'ouverture nommément ; un `extra_dirs` qui ne se résout pas
  est écarté et ANNONCÉ (`provider_notice` `roots_resolved`), donc jamais accordé le jour où sa
  cible apparaît. Résoudre n'élargit pas le périmètre : le chemin effectif nomme le même inode.
- `SessionHooks` (A7), trait neutre :
  ```rust
  #[async_trait]
  pub trait SessionHooks: Send + Sync {
      async fn before_tool(&self, call: &ToolCallInfo) -> HookVerdict { HookVerdict::Continue }
      async fn after_tool(&self, result: &ToolResultInfo) -> Option<String> { None }      // contexte ajouté
      async fn before_compaction(&self, info: &CompactionInfo) -> Option<String> { None } // instructions
      async fn compaction_directive(&self, info: &CompactionInfo) -> CompactionDirective { CompactionDirective::default() } // v8
      async fn before_turn(&self, ctx: &TurnContext) -> TurnDirective { TurnDirective::default() } // v4
      // v7 : les événements de Claude Code (ISO1), mêmes champs de sortie que son CLI
      async fn session_start(&self, info: &SessionStartInfo) -> HookReply { HookReply::none() }
      async fn user_prompt_submit(&self, prompt: &PromptInfo) -> HookReply { HookReply::none() }
      async fn before_stop(&self, info: &StopInfo) -> HookReply { HookReply::none() }
      async fn before_subagent_stop(&self, info: &SubagentStopInfo) -> HookReply { HookReply::none() }
      async fn notification(&self, info: &NotificationInfo) {}
  }
  pub struct HookReply { block: Option<String>, additional_context: Option<String>,
                         system_message: Option<String> }   // decision:"block"+reason, additionalContext, systemMessage
  pub struct SessionStartInfo { source: String }             // "startup" | "resume"
  pub struct PromptInfo { prompt: String }
  pub struct StopInfo { stop_hook_active: bool, last_assistant_message: Option<String> }
  pub struct SubagentStopInfo { stop_hook_active: bool, last_assistant_message: Option<String>,
                                agent_id: Option<String>, agent_type: Option<String> }
  pub struct NotificationInfo { notification_type: String, message: String, title: Option<String> }
  pub const STOP_HOOK_BLOCK_CAP: u32 = 9;
  pub enum HookVerdict { Continue, Deny { reason: String }, ReplaceInput(Value), AddContext(String),
                         RequireConsent { subject: String, reason: String } }
  pub struct TurnContext { turn_index: u32, current_model: String, input_chars: usize,
                           context_tokens: Option<u64>, tokens_spent: u64, usd_spent: Option<f64> }
  pub struct TurnDirective { model: Option<String>, reasoning_effort: Option<ReasoningEffort>,
                             omit_reasoning_effort: bool }   // v13 : false si absent
  pub struct CompactionDirective { model: Option<String> }   // v8 : CompactionDirective::model(m) / ::none()
  ```
  **`RequireConsent` (N23b)** : le hook ne décide pas à la place d'un humain : il nomme le **sujet** de
  l'appel (`subject`, p. ex. l'origine qu'un appel de navigateur atteindrait — assertée par le harnais,
  jamais lue dans le texte du modèle) et un motif. Le harnais pose la question par le canal de permission
  qu'il a déjà (`permission_ask` / `answer_permission`, périmètres `once` / `session`) ; une réponse
  `session` est mémorisée pour **ce sujet-là** (clé `outil\u{0}sujet`), jamais pour le nom d'outil seul :
  un « session » pour une origine n'ouvre aucune autre origine. Trois issues, aucune autre :
  - le couple outil+sujet est déjà approuvé pour la session → l'appel suit son cours, sans question ;
  - `interactive_permissions` vrai → question. `Allow` (l'`updated_input` est honoré comme partout),
    `Deny` (le motif est ce que le modèle lit), interruption → le tour s'arrête ;
  - sinon (session d'agent, délégation, runner : **personne** ne peut répondre) → l'appel est REFUSÉ et
    le modèle lit `reason`. Échec fermé, jamais ouvert.
  Un harnais sans canal de réponse sur son chemin de hook refuse (`deny`) plutôt que de laisser passer :
  c'est ce que fait la façade Claude Code, dont la parité « question dans le chat » reste une tâche à part.
  **`before_turn` (contrat v4, décision R3 du 2026-10-07)** : appelé AVANT que le harnais lise le modèle du
  tour. Une directive nommant un autre modèle du **même** provider rend ce modèle actif pour ce tour et les
  suivants, et le tour s'ouvre par `model_changed { model }` avant tout autre événement. La directive est
  honorée seulement si `set_model_live` ; sinon elle est dite par `provider_notice { kind:
  "model_directive_ignored", data: { model, capability: "set_model_live" } }` et le tour continue sur le
  modèle courant. Un hook sans réponse dans le délai (natif : `NativeConfig::hook_timeout` ; façade Claude :
  30 s) est ignoré avec `provider_notice { kind: "hook_timeout", data: { hook: "before_turn" } }`. Nommer le
  modèle courant, ou un nom vide, ne fait rien. C'est le point d'entrée du routage cognitif du backend
  (`GraphSessionHooks::before_turn`) : le harnais ne sait pas pourquoi, il obéit. Le changement d'ENDPOINT en
  cours de session n'existe pas (une session = un provider).
  **Effort de raisonnement (contrat v10)** : la même directive peut porter `reasoning_effort: low | medium |
  high` (`TurnDirective::with_reasoning_effort`, `ReasoningEffort`, serde `snake_case`) : combien le modèle
  doit réfléchir sur CE tour. À la différence du modèle, qui reste actif pour les tours suivants, l'effort
  vaut pour le tour demandé et rien après : sans effort de session, une directive muette envoie la `thinking` de
  l'instance, octet pour octet comme avant. Honoré seulement si `Capabilities::reasoning_effort` ; sinon dit
  par `provider_notice { kind: "reasoning_effort_ignored", data: { provider, reasoning_effort, capability:
  "reasoning_effort" } }` et le tour court tel quel, jamais une erreur. Natif : Messages API →
  `thinking: { type: "enabled", budget_tokens: 1024 | 4096 | 16000 }` et `max_tokens` relevé à au moins
  budget + 1024 (l'API exige budget < max_tokens) ; OpenAI-compatible → `reasoning_effort: "low" | "medium"
  | "high"`, jamais sur un préréglage `deepseek` (`EndpointQuirks::no_reasoning_effort`, la réflexion n'y est
  pas pilotée par ce champ : capacité absente, notice). Un endpoint qui REFUSE la surcharge (HTTP 400 ;
  Anthropic : qui nomme `thinking` / `budget_tokens`) est redemandé UNE fois sans elle et s'en souvient pour
  la vie de l'instance (quirk verrouillé, comme le nom du champ de raisonnement) : le tour n'échoue jamais
  pour un réglage que l'hôte a seulement demandé.
  **Effort en cours de conversation (contrat v13)** : `ReasoningEffort` a cinq niveaux ordonnés, `low |
  medium | high | xhigh | max`. `AgentSession::set_reasoning_effort(Option<_>)` pose l'effort de la SESSION :
  il vaut dès le tour suivant et jusqu'au prochain appel. L'ordre de décision d'un tour est directive de ce
  tour, sinon effort de la session, sinon valeur de lancement ; une directive est donc défaite au tour d'après.
  Pour un modèle qui ne prend aucun effort, `TurnDirective::model(m).without_reasoning_effort()`
  pose `omit_reasoning_effort: true` (omis si faux). Cette omission explicite prime même si le fil porte
  aussi un niveau. Elle rétablit le réglage de lancement si nécessaire (Claude Code) ou n'envoie aucune
  surcharge (natif). Si elle écarte un effort de session, le tour le dit une seule fois par
  `reasoning_effort_ignored`, sans annoncer le rétablissement par `reasoning_effort_applied`. Le choix de
  session subsiste pour le tour suivant. `with_reasoning_effort(level)` annule l'omission sur la directive.
  Si le plafond de coût natif refuse le modèle, son effort ou son omission sont refusés avec lui :
  le modèle courant garde le choix de session.
  Un changement est dit une fois, en tête du tour, par `provider_notice { kind: "reasoning_effort_applied",
  data: { provider, requested, applied } }` : `requested` est `null` au retour à la valeur de lancement ;
  `applied` est le niveau RELU auprès du moteur, `null` quand le moteur ne le dit pas. Ce qui n'a pas pris est
  dit par `reasoning_effort_ignored` et le tour court. Un hôte qui ne demande rien n'écrit rien de plus sur le
  fil. Par provider :
  - **Claude Code** : `apply_flag_settings { effortLevel }` puis `get_settings` (§15.8, §15.9), écrits avant
    l'entrée du tour et seulement si la valeur change. Mesuré sur le CLI 2.1.347 (requêtes de contrôle seules) :
    chaque réponse vient en quelques millisecondes ; un niveau inconnu répond `success` sans rien changer et
    `CLAUDE_CODE_EFFORT_LEVEL` l'emporte, d'où la relecture ; `effortLevel: null` rend le défaut du MODÈLE et
    non la valeur de lancement, d'où une lecture de celle-ci avant le premier changement. L'attente est bornée
    (2 s, puis 250 ms tant que le CLI se tait). CLI trop ancien, erreur, silence, ou modèle sans effort (Haiku
    4.5 relit `null`) → `reasoning_effort_ignored`. Sans niveau explicite au lancement, une lecture initiale
    impossible interdit toute écriture ; si seule la comparaison avec le défaut échoue, le niveau initial lu
    reste la valeur à rétablir. Un arrêt pendant le réglage termine le tour localement, sans envoyer le prompt.
    Un envoi abandonné libère sa réservation et le tour suivant corrige tout réglage déjà parti.
  - **Codex** : `turn/start.effort` (schéma 0.174.0, aucun vrai tour joué), collant côté serveur et sans valeur
    « défaut » : le retour réécrit le niveau de lancement (`thread/start` → `reasoningEffort`), sinon le défaut
    que `model/list` donne au modèle. `applied` est toujours `null`. Un `turn/start` refusé avec un effort est
    redemandé une fois sans lui. Dans ce cas, une seule notice `reasoning_effort_ignored` ouvre le flux du
    tour, même si sa notification de fin a précédé la réponse. `before_turn` n'y est toujours pas appelé :
    seul `set_reasoning_effort` agit.
    Après une reprise, la valeur de lancement est le dernier effort laissé sur le fil.
  - **Natif** : Messages API → `xhigh` = 32 000 et `max` = 62 000 jetons de réflexion ; OpenAI-compatible →
    `"xhigh"` / `"max"` tels quels. Sur les deux API, un HTTP 400 avec effort déclenche un seul nouvel
    essai sans surcharge. L’instance retient le refus si cet essai ouvre le flux ou si l’erreur nomme
    le champ. Un refus de `xhigh` ou `max` ne ferme que les niveaux à partir de celui-là ; celui de
    `low`, `medium` ou `high` ferme tous les niveaux. La capacité de session reste figée. L’endpoint
    rapporte le retrait sur la requête concernée (`ModelEndpoint::complete_observed`) : le premier
    repli et chaque tour qui redemande un niveau écarté donnent **une** notice `reasoning_effort_ignored`
    par tour, jamais `reasoning_effort_applied` sur ce même tour. Exception à l’annonce en tête de tour :
    un appel après un outil peut encore être refusé, donc un changement envoyé sans retrait est annoncé
    juste avant l’événement terminal. `applied` est toujours `null` : envoyer ne prouve pas l’application.
  - **ACP** : `Unsupported`.
  **`compaction_directive` (contrat v8, N-C1)** : un hook VOISIN de `before_compaction`, appelé juste
  après lui, avec le même `CompactionInfo` (automatique ou manuelle). Sa directive peut nommer le modèle
  qui ÉCRIT LE RÉSUMÉ — un modèle du **même** provider, pour ce résumé seulement : le modèle de la session
  ne change pas (aucun `model_changed`). Elle est honorée seulement si `Capabilities::compaction_model` :
  le résumé est demandé sur ce modèle (même endpoint) et c'est dit AVANT la requête, par
  `provider_notice { kind: "compaction_model", data: { provider, trigger, model, session_model } }` ; le
  coût du résumé est tarifé au prix de ce modèle. Sinon elle est dite par `provider_notice { kind:
  "compaction_model_ignored", data: { provider, trigger, model, capability: "compaction_model" } }` et le
  résumé est écrit par le modèle de la session — **jamais une erreur**. Nommer le modèle de la session, ou
  un nom vide, ne fait rien. Un hook sans réponse dans le délai est ignoré (`hook_timeout`, `hook:
  "compaction_directive"`). Un résumé qui échoue sur ce modèle (modèle inconnu de l'endpoint…) suit la
  règle de toute compaction : `compaction_failed`, historique intact, le tour continue. C'est le point
  d'entrée de la décision cognitive `utility.compaction` du backend (`GraphSessionHooks`) : le harnais ne
  sait pas pourquoi, il obéit.
  Pourquoi un hook voisin plutôt qu'un `before_compaction` qui rendrait aussi un modèle : la réponse de
  `before_compaction` est, pour la façade Claude Code, le `systemMessage` du `PreCompact` du CLI
  (§14.1) — un texte d'instructions, rien d'autre ; et un hook à défaut ne change rien pour un hôte v7
  (même forme que `before_turn` → `TurnDirective`).
  **Événements de Claude Code (contrat v7, ISO1)** : la sémantique est celle RELEVÉE sur le vrai CLI
  2.1.296 le 18/10/2026 (`claude-code-sdk-rs/tests/parity/claude-code-2.1.296/hooks-2026-10-18/`), pas
  celle de sa documentation. Chaque événement lit les champs de `HookReply` qui ont un sens pour lui :
  | Hook | Quand | `block` | `additional_context` | `system_message` |
  |---|---|---|---|---|
  | `session_start` (`SessionStart`) | une fois par session, avant son premier tour ; `source` `startup` / `resume` | ignoré (le CLI ne bloque pas un démarrage) | ouvre le message utilisateur du premier tour (gardé jusqu'au premier tour validé) | notice |
  | `user_prompt_submit` (`UserPromptSubmit`) | à l'arrivée de l'entrée du tour, avant tout | le tour s'arrête SANS requête : l'entrée n'est pas gardée, `provider_notice { kind: "prompt_blocked", data: { hook, reason } }` puis `done { completed, num_turns: 0, result_text: "UserPromptSubmit operation blocked by hook:\n<reason>\n\nOriginal prompt: <prompt>" }` | suit l'entrée dans le message lu par le modèle | notice |
  | `before_stop` (`Stop`) | le modèle a répondu sans appeler d'outil, le tour va se clore | le tour CONTINUE : la raison devient un message utilisateur `Stop hook feedback:\n<reason>`, le hook est redemandé à la réponse suivante avec `stop_hook_active: true` ; le 9ᵉ blocage d'affilée (`STOP_HOOK_BLOCK_CAP`, le défaut du CLI) est passé outre : `provider_notice { kind: "stop_hook_block_cap" }` et le tour se clôt | ignoré | notice |
  | `before_subagent_stop` (`SubagentStop`) | idem pour un sous-agent : le natif l'appelle à la place de `before_stop` dans une session de `lineage.depth >= 1` ; la façade Claude Code, pour les sous-agents du CLI | le sous-agent continue, la raison en message | ignoré | notice |
  | `notification` (`Notification`) | un appel attend la permission de l'utilisateur (`permission_prompt`, « Claude needs your permission to use <outil> ») ; la façade transmet aussi celles que le CLI envoie (autres types) | — (observation seule ; non attendu par le tour) | — | — |
  Une notice `system_message` est `provider_notice { kind: "hook_system_message", data: { provider, hook,
  message } }` (le CLI l'affiche « <Event> says: <message> » à l'utilisateur, jamais au modèle). Un hook
  sans réponse dans le délai est ignoré comme les autres (`hook_timeout`) : rien n'est bloqué.
  `Capabilities.hooks` dit si le provider appelle les hooks **de la boucle outil/compaction**
  (`in_protocol`), sait seulement lancer une commande (`command` — pas d'exécutable relais en v1) ou
  ne sait pas (`none`). Dans les deux derniers cas `open()` **ignore** ces trois points et le backend
  applique son repli (injection par tour, observation de `ToolResult`), signalé par un
  `ProviderNotice { kind: "hooks_not_supported" }` en tête de `out_of_band()`.
  Les points de **cycle de vie** servis hors boucle (les frontières que l'adaptateur compose
  lui-même : `session_start` avant le premier tour, `user_prompt_submit` avant la requête,
  `notification` quand un outil attend une personne) sont déclarés par
  `Capabilities.hook_points` (additif ; absent ⇒ dérivé de `hooks`, `InProtocol` → tous). La notice
  dit alors l'état **point par point** : `data.honored` liste les points servis, `data.points` donne
  pour chacun des autres la limite du protocole (`HookPointLimit` : `announcement_only`,
  `no_mid_turn_injection`, `no_instruction_channel`, `not_carried`). Quelle que soit la case, **une
  annonce émise une fois l'appel démarré ne contrôle pas l'appel**. Matrice et preuves :
  `docs/hooks-parity.md`.
- Extensions reconnues en v1 : `claude_code` = `{ cli_path, setting_sources, betas, fallback_model,
  permission_prompt_tool, append_system_prompt_preset, extra_args }` ; `codex` =
  `{ codex_home, sandbox }` ; `acp` = `{ command, args }` (normalement portés par l'instance).
- Refus d'ouverture (`open` / `resume`) : `policy` plus permissive que `policy_ceiling` →
  `Unsupported { capability: "policy_ceiling" }` ; serveurs MCP demandés
  sans `per_session_mcp` → `Unsupported { capability: "per_session_mcp" }`.

## 4. `AgentEvent`

Sérialisation : `#[serde(tag = "type", rename_all = "snake_case")]`, `#[non_exhaustive]`. Tout
consommateur a un bras `_` (un événement inconnu est ignoré et journalisé, jamais une panique).
`parent` = identifiant de l'appel d'outil parent quand l'événement vient d'un sous-agent imbriqué
(`parent_tool_use_id` côté Claude) ; absent sinon. `seq: Option<u64>` = numéro du message d'origine
côté provider : les événements issus d'un même message partagent le même `seq` (le backend s'en sert pour
regrouper une sortie hors tour en un seul `background_output`).

| Variante (`type`) | Champs |
|---|---|
| `session_started` | `provider_session_id: Option<String>`, `model: Option<String>`, `policy_mode: Option<PolicyMode>`, `native_mode: Option<String>`, `tools: Vec<String>`, `mcp_servers: Vec<McpServerStatus { name, status }>`, `cwd: Option<String>` |
| `user_echo` | `text: String`, `seq`, `parent` — message utilisateur réémis par le provider (rejeu, ou sortie hors tour) |
| `text` | `text: String`, `seq`, `parent` |
| `thinking` | `text: String`, `signature: Option<String>`, `seq`, `parent` |
| `delta` | `kind: text \| thinking \| tool_input`, `text: String`, `index: Option<u32>`, `tool_call_id: Option<String>`, `parent` |
| `tool_call` | `id`, `name`, `input: Value`, `category: ToolCategory`, `canonical: Option<String>`, `input_complete: bool`, `seq`, `parent` |
| `tool_result` | `id` (celui du `tool_call`), `output: Option<ToolOutput>`, `is_error: bool`, `seq`, `parent` |
| `permission_ask` | `request_id`, `tool_name`, `input: Value`, `category`, `canonical`, `tool_call_id: Option<String>`, `scopes: Vec<PermissionScope>`, `parent` |
| `question` | `question_id`, `tool_call_id: Option<String>`, `reply: turn \| call`, `input: Value`, `questions: Vec<QuestionSpec { question, header: Option<String>, options: Vec<{ label, description: Option<String> }>, multi_select: bool }>`, `parent` |
| `compaction` | `phase: started \| completed`, `trigger: Option<manual \| auto>`, `pre_tokens: Option<u64>` |
| `background_tasks` | `tasks: Vec<BackgroundTask>` — instantané COMPLET à chaque émission |
| `task_update` | `phase: started \| progress \| updated \| notification`, `task_id: Option<String>`, `tool_call_id: Option<String>`, `description: Option<String>`, `status: Option<String>`, `summary: Option<String>`, `event_id: Option<String>`, `data: Value` |
| `model_changed` | `model: String` |
| `policy_mode_changed` | `mode: PolicyMode`, `native_mode: Option<String>` |
| `done` | `stop_reason: StopReason`, `subtype: Option<String>`, `is_error: bool`, `result_text: Option<String>`, `usage: Usage`, `cost: Cost`, `duration_ms: u64`, `duration_api_ms: Option<u64>`, `num_turns: u32`, `model: Option<String>`, `provider_session_id: Option<String>`, `structured_output: Option<Value>`, `error: Option<ProviderError>` (échec classé derrière `is_error` ; le tour finit quand même par `done`, usage et coût conservés) |
| `error` | `error: ProviderError` — TERMINAL pour le tour (ou la session si `!error.retryable()` et que le processus est mort) |
| `quota` | `quota: QuotaSnapshot { windows: Vec<QuotaWindow { kind, utilization: Option<f64> (0..1), resets_at_ms: Option<u64>, status: allowed \| warning \| exhausted }>, source: live \| manual, observed_at_ms: Option<u64> }` — contrat v9 (QUOTA) : ce que le provider dit des limites du COMPTE ; émis par Claude Code à chaque tour (`rate_limit_event.rate_limit_info`, relevé réel dans `tests/parity/claude-code-2.1.296/rate_limit_event.ndjson`) et par Codex à chaque `account/rateLimits/updated` ; non terminal, jamais une erreur. `observed_at_ms` est posé par l'hôte à la réception. |
| `provider_notice` | `kind: String`, `data: Value` — diagnostic propre au provider ; **aucune information affichée aujourd'hui pour Claude Code n'y passe** (A5) |

Types liés :

- `ToolCategory` (A8) : `command | read | edit | search | web | mcp | agent | other`. Fournie par
  l'adaptateur. `canonical` est l'alias stable de l'outil pour le rendu et les motifs
  (`mcp__<serveur>__<outil>` pour tout outil MCP, quel que soit le nommage natif — opencode nomme
  `serveur_outil`, l'adaptateur normalise).
- `ToolOutput` : `text(String) | blocks(Vec<Value>)` (sérialisé non étiqueté : chaîne ou tableau).
- `PermissionScope` : `once | session | always`.
- `BackgroundTask` : `{ id, kind: shell | monitor | agent | other, description, status: running |
  completed | failed | killed, started_at_ms: Option<u64>, tool_call_id: Option<String>,
  parent: Option<String>, pid: Option<u32> }` (`pid` = diagnostic, optionnel).
- `Usage` : `{ input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
  reasoning_tokens : Option<u64> chacun, context_tokens: Option<u64>, by_model: Vec<ModelUsage> }` ;
  `ModelUsage { model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
  cost_usd: Option<f64>, context_window: Option<u64> }`. Un compteur inconnu vaut `None`, pas 0.
- `Cost` : `{ usd: Option<f64>, basis: reported | priced | free | subscription | unknown }` (A5,
  A21). `usd == None` quand le modèle n'a pas de prix connu ; jamais 0 fictif, jamais le
  `total_cost_usd` d'un CLI pour un modèle qu'il ne connaît pas.
- `StopReason` : `completed | max_turns | max_tokens | interrupted | refusal | budget_exceeded |
  error`. `subtype` conserve la chaîne native (`success`, `error_max_turns`,
  `error_during_execution`…) : l'auto-continue du backend se décide sur `stop_reason == max_turns`.

Invariants (vérifiés par `testkit::conformance`) :

1. Un flux de tour se termine par exactement un `done` ou un `error`, puis se ferme.
2. Tout `tool_result.id` et tout `permission_ask.tool_call_id` renvoie à un `tool_call.id` déjà émis
   dans la session.
3. Les `delta` sont des indices de progression : le `text` / `thinking` / `tool_call` complet est
   toujours émis ensuite. Un consommateur qui ignore les `delta` ne perd rien.
4. `tool_call` peut être émis deux fois pour le même `id` : d'abord `input_complete: false` (début
   de bloc en flux, entrée vide), puis `input_complete: true` avec l'entrée entière.
5. `session_started` est émis au plus une fois par processus de provider, au premier tour ou sur
   `out_of_band()` s'il arrive avant tout tour.

## 5. `Capabilities` (A4) et replis

Par MODÈLE (`provider.capabilities(model)`), figées sur la session à l'ouverture
(`session.capabilities()`), sérialisées telles quelles dans `GET /api/chat/providers` et
`system_init.capabilities` (A42). `#[non_exhaustive]` ; construction par `Capabilities::none()`
puis affectation des champs.

| Champ | Type | Repli quand absent (obligatoire, un scénario de conformité par ligne) |
|---|---|---|
| `interactive_permissions` | `bool` | Pas de `permission_ask` : la politique seule décide ; ce qui demanderait est REFUSÉ (`tool_result` en erreur « permission denied by policy ») ; `answer_permission` → `Unsupported` ; un `HookVerdict::RequireConsent` est REFUSÉ aussi (le motif du hook) — personne à qui demander |
| `permission_scopes` | `Vec<PermissionScope>` | Une portée non listée dans une réponse → `Unsupported { capability: "permission_scope" }` ; le frontend ne propose que les portées listées |
| `sandbox` | `none \| workspace \| full` | `none` : information pour l'utilisateur (ce qui isole les outils), **pas une barrière** : `trust` s'ouvre sur tout provider (décision du 2026-10-07, remplace A35) |
| `secret_isolation` | `bool` | `false` : le registre refuse l'instance pour un projet soumis au consentement (porte A32) ; jamais ouvert « quand même » |
| `per_session_mcp` | `bool` | `open()` avec `mcp_servers` non vide → `Unsupported { capability: "per_session_mcp" }` |
| `hooks` | `in_protocol \| command \| none` | Boucle outil/compaction : `none` ⇒ ces trois points de `spec.hooks` sont ignorés + `provider_notice { kind: "hooks_not_supported" }` nommant, point par point, la limite du protocole (`data.points`) et les points servis (`data.honored`) ; repli backend (A7). Les points de cycle de vie servis hors boucle sont dans `hook_points` (cf. `docs/hooks-parity.md`) |
| `hook_points` | `{session_start, user_prompt_submit, before_stop, before_subagent_stop, notification}` (optionnel, v12) | Absent : chaque point suit `hooks` (`in_protocol` → tous). Présent : seuls les points vrais sont servis ; les autres sont nommés dans la notice `hooks_not_supported`. Un point servi par la capacité et absent de `honored`, ou l'inverse, fait échouer la conformité |
| `subagents` | `nested \| separate_thread \| none` | `none` : repli par session enfant PO (A18) ; `separate_thread` : les événements de l'enfant portent `parent` = identifiant du fil enfant |
| `compaction_signal` | `bool` | Aucun `compaction` émis ; le backend ne promet pas de bandeau ; `before_compaction` jamais appelé |
| `compaction_manual` | `bool` | `compact` → `Unsupported { capability: "compaction_manual" }` (le CLI compacte seul : Claude Code reçoit `/compact` comme un prompt) ; le backend n'offre pas de compaction manuelle. Présent : `compact(instructions)` résume l'historique hors seuil (voir ci-dessous) |
| `compaction_model` | `bool` | v8 : une directive `compaction_directive` est dite par `provider_notice { compaction_model_ignored }` et le résumé est écrit par le modèle de la session, sans erreur (Claude Code : le CLI ne permet pas de nommer un autre modèle de résumé, MESURÉ sur 2.1.296 — `claude-code-sdk-rs/tests/parity/claude-code-2.1.296/compaction-model-2026-10-18/`). Présent : le résumé est écrit par le modèle nommé, annoncé par `provider_notice { compaction_model }` |
| `thinking` | `bool` | Aucun `thinking` ; pas d'erreur |
| `images` | `bool` | `send_turn` avec un bloc image → `Unsupported { capability: "images" }` |
| `tools` | `bool` | `open()` avec `mcp_servers` non vide ou préflight d'outil → `ModelNoTools` |
| `context_window` | `Option<{ value: u64, source: reported \| catalog \| configured \| probed \| assumed }>` | `None` : budget en tokens impossible → run budgété refusé (A21) ; jamais de 200000 implicite |
| `set_model_live` | `bool` | `set_model` → `Unsupported { capability: "set_model_live" }` ; une directive `before_turn` → `provider_notice { model_directive_ignored }` ; modèle verrouillé dans l'UI. Présent : le modèle ACTIF (après `set_model` ou directive) gouverne la fenêtre de compaction et la base de coût du tour ; `capabilities()` reste l'instantané d'ouverture (A4) |
| `reasoning_effort` | `bool` | v10 : un `TurnDirective::reasoning_effort` est dit par `provider_notice { reasoning_effort_ignored }` et le tour court comme il l'aurait fait, sans erreur et `set_reasoning_effort` rend `Unsupported` (ACP ; natif sur un endpoint non piloté par ce champ). Claude Code et Codex, sur un modèle connu sans effort, gardent la valeur pour un modèle suivant et disent `reasoning_effort_ignored`. Présent : l'effort de la session (v13) ou de la directive est appliqué aux tours concernés (natif : budget `thinking` Anthropic, `reasoning_effort` OpenAI-compatible ; Claude Code : `apply_flag_settings` ; Codex : `turn/start.effort`) ; un endpoint qui le refuse est redemandé une fois sans et s'en souvient |
| `native_question` | `bool` | Aucun `question` natif ; le backend synthétise `ask_user_question` et répond par un tour utilisateur (A45) ; `answer_question` → `Unsupported` |
| `images_source` | `unknown \| adapter \| catalog \| reported \| configured \| probed` | v11 : provenance du booléen `images`, défaut `unknown` pour les anciens instantanés ; inconnu ne constitue pas un refus du modèle ; déclaration catalogue/handshake ne constitue pas une mesure visuelle |
| `tool_cancel` | `bool` | `cancel_tools` → `Unsupported { capability: "tool_cancel" }` ; seul `interrupt` reste |
| `background_tasks` | `bool` | Aucun `background_tasks` / `task_update` ; `cancel_tools(task)` → `Unsupported` |
| `resume` | `bool` | `resume()` → `Unsupported { capability: "resume" }` ; `resume_token()` rend `None` |
| `cost` | `reported \| priced \| free \| subscription \| unknown` | `unknown` : `done.cost.usd == None`, `basis: unknown` ; budget en USD refusé |

Valeurs de référence (v1, à confirmer par la conformité de chaque adaptateur) :

| Capacité | Claude Code | Natif (OpenAI-compat.) | Codex app-server | ACP |
|---|---|---|---|---|
| interactive_permissions | oui | oui (émises par la boucle) | oui | oui |
| permission_scopes | once, session, always | once, session | once, session | once, always |
| sandbox | none | none (outils MCP seuls) | workspace | none |
| secret_isolation | oui (env en liste blanche, MCP hors argv) | oui | oui (`env_vars` par nom) | oui (env par JSON stdio) |
| per_session_mcp | oui | oui | oui (un processus par session) | oui, sauf `AcpConfig::per_session_mcp = false` ou refus appris (`openclaw acp`) |
| hooks | in_protocol | in_protocol (boucle locale) | command | none |
| subagents | nested | none (outil `Agent` du harnais quand l'hôte le sert : `SessionHooks::run_subagent`, repli A18) | separate_thread | none |
| compaction_signal | oui | oui | oui | non |
| compaction_manual | non (le CLI compacte seul) | oui | non | non |
| compaction_model | non (le CLI résume avec le modèle de la session : directive → `compaction_model_ignored`) | oui (même endpoint, ce résumé seulement) | non (hook jamais appelé : hooks `command`) | non (hooks `none`) |
| thinking | oui | selon modèle | oui | oui |
| images | oui (A12 révisée : blocs de contenu dans l'ordre de l'utilisateur, local et SSH ; source adapter) | selon modèle (v5 : catalogue, sonde d'un pixel en option, déclaration d'instance) | selon model/list.inputModalities (v11 ; source catalog) | selon promptCapabilities.image de cette connexion (v11 ; source reported) |

Règle `images` par moteur (A12, révisée en v5, puis pour Claude Code et en v11 pour Codex/ACP) :
le refus systématique historique de Codex/ACP est remplacé par le transport négocié. Codex garde les
`inputModalities` de toutes les pages de `model/list` (faits cachés inclus, visibilité du sélecteur séparée,
budget global borné) et n'active une image que pour le modèle actif explicitement déclaré
compatible ; contrôle et paramètres du tour viennent du même état verrouillé pour ne pas envoyer
une image sur un autre modèle après une bascule concurrente. Un catalogue absent, illisible ou
expirant laisse `false` + `images_source: unknown`.
ACP fige le `promptCapabilities.image` de SON handshake (`reported`), jamais celui d'une ouverture concurrente.
`tests/image_wire_parity.rs` prouve les blocs réellement reçus par les faux serveurs, et
`tests/codex_real_schema.rs` les compare aux schémas de vrais app-server : ce n'est PAS une mesure de vision
sur modèle réel, qui reste un critère séparé. **Décision v5 (natif)** : `images` est la
vision du MODÈLE, jamais un « non » du harnais. `true` seulement si elle est établie, dans cet ordre : le catalogue
`/models` la dit (`ModelInfo.supports_images` : `architecture.modality` « text+image->text » et
`architecture.input_modalities` d'OpenRouter, listes `input_modalities` / `modalities`, liste `capabilities`
contenant `vision`, booléens `supports_vision` / `supports_images` / `vision` ; une liste qui ne nomme pas l'image
vaut `false`) ; sinon la sonde d'un pixel si l'instance l'active (`EndpointQuirks.vision_probe`, défaut non) ; sinon la
déclaration de l'instance (`EndpointQuirks.vision: Option<bool>`). Rien de tout cela : inconnu, ce que `Capabilities`
(un `bool`) rend `false` — l'inconnu reste distinct dans `ModelInfo.supports_images` / `EndpointProbe.images`
(`Option<bool>`, `None`) et n'est pas mis en cache comme un « non » par la sonde. `message_images` est joué pour
de vrai par `native_conformance` sur un modèle dont le catalogue dit la vision. **Décision Claude Code** : `images` est
`true`, instance locale ET distante (SSH : le même stream-json passe sur stdin). Un tour avec au moins une image est écrit
par `InteractiveClient::send_message_blocks` : un message `user` dont `content` est la liste des blocs DANS L'ORDRE de
`TurnInput.blocks` (texte `{type:text,text}`, image `{type:image,source:{type:base64,media_type,data}}` ; un bloc de
texte vide est omis) — contrairement au natif, le CLI prend texte et images entrelacés. Avant d'écrire, chaque image est
vérifiée (`providers/claude_code/input.rs`) : `media_type` parmi `image/png`, `image/jpeg`, `image/gif`, `image/webp`
(les types de `UserContentBlock::Image` et du `Read` de `nexus-tools`), `data_base64` en base64 standard complété sans
préfixe `data:` ni blanc, au plus 5 Mio décodés (`MAX_IMAGE_BYTES` du `Read` de `nexus-tools`, limite par image de l'API
Anthropic derrière le CLI) ; sinon `InvalidRequest`, rien n'est écrit et aucun tour n'est ouvert. Un tour de texte seul
reste la chaîne `content: "<texte>"` d'avant, octet pour octet. `message_images` est joué (et non replié) par
`claude_code_conformance` ; le bloc traverse le faux ssh (`claude_code_remote`). Changement de VALEUR d'une capacité
sur un provider, aucune forme sérialisée ne bouge : `CONTRACT_VERSION` reste 5 à cette date (§16 ; 6 depuis `compact`).
| tools | oui | selon modèle (sonde) | oui | oui |
| context_window | reported | configured / probed | configured | None |
| set_model_live | oui (`set_model` de contrôle ; `before_turn` → `set_model` écrit avant l'entrée du tour) | oui (entre deux tours ; `before_turn` appliqué au tour qui commence, fenêtre et coût du modèle actif) | oui (par tour ; hooks `none` : `before_turn` jamais appelé) | non (directive → `model_directive_ignored` si les hooks étaient honorés ; ils ne le sont pas) |
| reasoning_effort | oui (v13 : `apply_flag_settings` entre deux tours, relu par `get_settings`) ; non pour un modèle connu sans effort | oui si l'endpoint l'écrit (`ModelEndpoint::applies_reasoning_effort` : Anthropic oui, OpenAI-compatible oui sauf `no_reasoning_effort` — préréglage `deepseek` : non, notice) | oui (v13 : `turn/start.effort`, par `set_reasoning_effort` seulement — hooks `command`, `before_turn` jamais appelé) ; non pour un modèle listé sans effort | non (hooks `none`, `set_reasoning_effort` → `Unsupported`) |
| native_question | oui (`AskUserQuestion`) | oui si `NativeConfig::ask_user_question` et modèle à outils (`AskUserQuestion` du harnais, `reply: turn`) | non (expérimental) | non |
| tool_cancel | oui (par PID, dans l'adaptateur ; Unix et local seulement : par SSH ou hors Unix, non, et `cancel_tools` → `Unsupported { tool_cancel }`) | oui (jeton d'annulation) | non | non |
| background_tasks | oui | oui quand la session a le `Bash` de son serveur `nexus` (`nexus-tools` ; `capabilities(modèle)` : `default_tools` configuré et modèle à outils) | non | non |
| resume | oui | oui (transcript) | oui | selon `loadSession` |
| cost | reported (subscription si OAuth) | priced / free / unknown | unknown (tokens seuls, A40) | reported si `Cost` présent, sinon unknown |
| turn.duration_limit (ISO5) | aucune par défaut (le CLI n'a pas de limite de durée par tour) | aucune par défaut (`NativeConfig::new` : `turn_timeout_ms: None`) ; posée (`limits.turn_timeout_ms`), elle est tenue : notice `turn_time_limit { limit_ms, elapsed_ms }`, `done error_timeout`, travail du tour gardé, ligne `[system]` en tête du message utilisateur suivant ; le délai d'inactivité du flux du modèle (120 s) reste | aucune par défaut ; posée, tenue (`done { error: timeout }`) | aucune par défaut ; posée, tenue (`done { error: timeout }`) |
| session.token_budget (ISO5) | aucun (le CLI n'a pas de budget de jetons de session) | aucun par défaut (`limits.max_tokens: None`) ; posé, il compte entrée hors cache + écritures de cache + sortie (lectures de cache exclues), notice `session_budget_reached`, ligne `[system]` au tour suivant qui s'exécute, compteur remis à zéro par `resume` | refusé à l'ouverture (`Unsupported { limits }`) | refusé à l'ouverture (`Unsupported { limits }`) |

Écarts constatés à l'implémentation du natif (`claude-code-sdk-rs/src/providers/native/`, feature
`provider-native`, `NativeProvider` / `NativeConfig`) :

- **`hooks` = `in_protocol`** : la boucle du harnais appelle `SessionHooks`. `before_tool` passe après le
  contrôle d'exposition et AVANT la politique (une entrée remplacée est donc jugée comme une autre ;
  `ReplaceInput` doit rester un objet JSON), `after_tool` ne s'appelle que pour un appel qui a couru et son
  texte suit le résultat dans le message d'outil lu par le modèle (pas dans l'événement `tool_result`),
  `before_compaction` joint son texte aux instructions du résumé. Un hook qui ne répond pas dans
  `NativeConfig::hook_timeout` (30 s) est ignoré avec `provider_notice { kind: "hook_timeout" }` ; l'arrêt
  du tour l'abandonne aussi. Plus de `hooks_not_supported` pour le natif. Les événements de Claude Code (v7, §3) :
  `session_start` et `user_prompt_submit` sont appelés par `run_turn` avant `before_turn` (un prompt bloqué
  n'appelle pas `before_turn` et ne coûte aucune requête) ; le hook d'arrêt est appelé par `iterate` à une réponse
  sans appel d'outil terminée normalement (pas `max_tokens`, pas un refus, pas après une question), et un blocage
  compte comme une itération (`max_turns` le borne aussi) ; `notification` est lancé sans être attendu juste
  avant chaque `permission_ask`. Un `RequireConsent` y devient une
  question posée par `ask()` (`loop::execute`), donc une `permission_ask` ordinaire : rien de plus n'est
  offert au modèle, et un harnais qui ne peut pas demander (agent, délégation, runner) refuse l'appel avec
  le motif du hook. `before_turn` est appelé par
  `run_turn` avant la lecture du modèle ; sa directive passe par `Core::apply_model`, comme `set_model` :
  le modèle devient actif et `State.active_window` / `State.active_cost` / `State.active_images` sont recalculés
  depuis la sonde ou le catalogue du provider (`ModelFacts::active` ; un modèle jamais vu est sondé une fois, au
  mieux ; sa vision est demandée à part, `ModelEndpoint::probe_images`, quand il n'est pas sondé). `send_turn`
  refuse une image si le modèle ACTIF n'a pas la vision ; si une directive `before_turn` rend actif un modèle sans
  vision après l'acceptation, le tour se termine en `done { is_error, error: unsupported images }` sans rien
  envoyer ni rien valider dans le transcript. L'historique écrit sur un modèle avec vision et rejoué à un modèle
  sans : chaque image y devient `[image omitted: the active model has no vision] (<type>)` sur le fil (le
  transcript la garde). La
  compaction (`maybe_compact`) et le coût du tour (`terminal_event`) lisent l'ACTIF, pas l'instantané : un
  modèle plus petit choisi pour un tour compacte là où celui d'ouverture ne compactait pas, un modèle sans
  prix rend `cost.usd = None` même si celui d'ouverture en avait un.
- **Compaction manuelle (v6, `compaction_manual` = oui)** : `compact(instructions)` réutilise la compaction
  automatique HORS seuil (`loop::compact_history`, la même fonction) sur l'historique validé : même résumé
  (`SUMMARY_SYSTEM_PROMPT`), les `instructions` (vides ignorées) ajoutées au prompt du résumé, puis le
  `systemMessage` de `before_compaction` (appelé avec `trigger: "manual"` et `custom_instructions`) AJOUTÉ après
  elles ; `keep_recent` derniers messages intacts ; événements `compaction started` / `completed` avec
  `trigger: manual` sur le flux hors tour (aucun tour en cours), `images_compacted` si besoin. Refusée en
  `TurnInProgress` pendant un tour, et un tour est refusé pendant qu'elle court. `CompactOutcome { compacted,
  tokens_before, tokens_after, messages_summarised }` (estimations, système compris) ; historique trop court
  ⇒ `compacted: false`, aucun appel à l'endpoint. Un résumé qui échoue rend l'erreur typée (et
  `provider_notice { compaction_failed, trigger: "manual" }`), l'historique reste intact et rien n'est
  réécrit dans le transcript. `compaction.enabled = false` ne l'empêche pas : il règle l'automatique.
- **Modèle de résumé (v8, `compaction_model` = oui)** : `loop::compact_history` (automatique et manuelle)
  demande `compaction_directive` après `before_compaction` ; un modèle nommé autre que l'actif écrit le
  résumé (`summary_request` sur ce modèle, même endpoint, second essai à budget doublé compris), annoncé par
  `provider_notice { compaction_model }` avant la requête, et le coût du résumé est tarifé à son prix. Le
  modèle actif de la session ne bouge pas : la requête suivante repart sur lui.
- **`capabilities(model)` est synchrone** : il lit ce qui a été sondé. Tant qu'un modèle n'est pas sondé
  (`refresh_capabilities(model)`, ou `open`, qui sonde), `tools` est `false`, `thinking` `false`,
  `context_window` `None` ; rien n'est affirmé sans preuve. `thinking` = la sonde a vu un champ de
  raisonnement. `context_window` : configuré, sinon `probed`, sinon `catalog` ; `None` ⇒ aucune
  compaction automatique (l'erreur typée `context_too_small` sort quand l'endpoint refuse).
  `cost` : `free` si configuré, `priced` si le modèle a un prix, sinon `unknown`.
- **Portées** : `once` et `session` (`always` n'a nulle part où être gardé) ; `always` répond
  `Unsupported { permission_scope }`. `subagents`, `sandbox` : absents ; `native_question` : voir ci-dessous ;
  `answer_question` → `Unsupported { native_question }` (`Unsupported { answer_question }` quand le harnais a
  sa question : elle se répond par un tour), mode `trust` accepté à
  l'ouverture et à chaud (la politique locale autorise tout appel que ne refuse pas un `deny`).
- **Outils du harnais (P18/CTX2, `providers/native/builtin.rs`)** : trois outils sans serveur (`AskUserQuestion`,
  `Agent`, `ToolSearch`), sous les noms et formes
  d'entrée de Claude Code, jamais soumis à une demande de permission. Politique comme sur Claude Code : un `deny` nu
  (`Agent`, ou `Task` son autre nom, `AskUserQuestion`, `ToolSearch`) retire l'outil ; un `deny` à argument est jugé à l'appel sur
  l'argument de Claude Code, le `subagent_type` (`Agent(Explore)`), en échec fermé quand l'appel n'en nomme pas
  (`builtin::denied`, sur l'entrée laissée par `before_tool`) ; une liste `allow` ne les masque pas (sur Claude Code elle
  ne fait qu'approuver) et `plan_only` les garde ; `before_tool` / `after_tool` s'appliquent (un refus de `before_tool` :
  ni question, ni sous-agent). L'hôte borne le nombre de sous-agents simultanés et leur dépense : le harnais transmet
  chaque appel (en parallèle dans une étape) sans compter leur coût dans le budget du parent ; une session enfant
  du même harnais doit être ouverte avec `lineage.depth >= 1` (seule garde de récursion du harnais).
  `AskUserQuestion` est offert quand l'hôte le demande (`NativeConfig::ask_user_question`, défaut non : un hôte qui
  ne montre pas la question ne doit pas laisser le modèle attendre) à un modèle à outils, ce que dit
  `native_question` ; un appel émet `question { reply: turn }` (`question_id` = `q_<id de l'appel>`,
  `tool_call_id` = l'appel, `questions` lues comme pour Claude Code), le résultat dit au modèle que la réponse
  viendra au prochain message, et le tour se termine en `done completed` une fois les appels de l'étape finis
  (A45 : la réponse est un tour). `Agent` est offert quand les hooks de la session disent `runs_subagents()`, à un
  modèle à outils, jamais à une session enfant (`lineage.depth > 0` : profondeur 1, A17) ; un appel attend
  `SessionHooks::run_subagent(SubagentRequest { tool_call_id, description, prompt, subagent_type, input })`,
  sans la limite `hook_timeout` (la limite du tour s'applique), et sa réponse est le `tool_result` (`Err` : un
  résultat en erreur, le tour continue) ; l'arrêt du tour ou l'annulation de l'appel abandonne le futur, ce qui
  dit à l'hôte d'arrêter le sous-agent. `subagents` reste `none` : aucun événement ne porte `parent`, le
  sous-agent est la session enfant de l'hôte (A18).
  **En arrière-plan (ISO2)** : un hôte qui répond `true` à `runs_background_subagents()` (défaut `false`) voit le schéma
  de `Agent` gagner `run_in_background: boolean` ; un appel qui le pose atteint `run_subagent` avec
  `SubagentRequest::run_in_background = true`. L hôte répond **tout de suite** (le texte de lancement que le modèle
  lit) et porte lui-même la vie du sous-agent et sa notification de fin vers la conversation ; le harnais n attend
  que cette première réponse, donc ni la fin ni le délai du tour n atteignent l enfant. Sans cette capacité le
  schéma n offre pas le drapeau et un appel qui le pose quand même tourne au premier plan.
- **Outils différés et `ToolSearch` (CTX2, `NativeConfig::deferred_tools`)** : une liste de noms exacts ou de
  préfixes finissant par `*` (`mcp__po__*`), vide par défaut — **vide, rien ne change** (liste d'outils identique
  octet pour octet à celle d'avant). Quand elle diffère au moins un outil que la session possède, les définitions
  des outils différés sont **retenues** (elles ne partent pas sur le fil, `SessionStarted.tools` ne les liste pas)
  et le modèle reçoit à la place `ToolSearch`, troisième outil du harnais, du même nom et de la même forme que
  celui de Claude Code : entrée `{ query: string (requis), max_results: number (défaut 5) }`, `query` =
  `select:A,B` (noms exacts) ou des mots-clés (recherche sur nom + description, `max_results` meilleurs). Le
  résultat porte les définitions complètes (nom, description, schéma JSON) dans un bloc `<functions>` lisible par
  le modèle ; un outil trouvé devient **chargé** pour le reste de la session : envoyé dans chaque requête
  suivante, **ajouté en fin de liste** (le préfixe déjà envoyé ne bouge pas : le cache tient, CTX0 — la liste
  chargée ne rétrécit jamais), et appelable dans le même tour. Seuls les outils que la politique expose sont
  trouvables ; une recherche sans résultat est un `tool_result` d'erreur qui ne charge rien ; l'appel d'un outil
  différé **non chargé** est un `tool_result` d'erreur explicite qui dit d'appeler `ToolSearch` d'abord — jamais
  une exécution silencieuse (`tools::is_deferred`, `ToolRegistry::specs_deferred`, `loop::tool_search`).
- **Tâches de fond** : `background_tasks` est vrai pour une session dont le serveur `nexus` (`nexus-tools`)
  sert `Bash` (le cas par défaut : `capabilities(modèle)` le dit quand `default_tools` est configuré et que le
  modèle appelle des outils ; une politique qui retire `Bash` le rend faux pour la session, sinon
  `cancel_tools(task)` → `Unsupported { background_tasks }`). La table des tâches (`providers/native/tasks.rs`)
  ne lit jamais le texte du modèle : `structuredContent.background_task` `{ id, kind, command, output_file, pid,
  status }` des résultats `Bash` (`run_in_background`), `Monitor` et `TaskStop` du serveur `nexus` (un autre
  serveur n'est pas lu), et la notification `notifications/message` du logger `nexus-tools/tasks`
  `{ task_id, event: "ended", status, exit_code }` (stdio seulement). L'`id` est celui de `nexus-tools`,
  `tool_call_id` l'appel qui a lancé la tâche, `pid` le groupe de processus. Chaque changement émet un
  `background_tasks` COMPLET (après le `tool_result` de l'appel, ou hors tour) ; une ligne de `Monitor`
  (logger `nexus-tools/monitor`) émet `task_update { phase: progress, task_id, summary: ligne }`.
  `cancel_tools(task { id })` appelle le `TaskStop` du serveur `nexus` (le groupe de processus est tué, puis
  `background_tasks` avec `status: killed`) et rend `tools_cancelled: 1` (`killed_pids` = le groupe) ; une
  tâche déjà finie rend 0, un id inconnu `invalid_request` ; un tour en cours continue. `TaskStop` est dans
  le `--tools` du processus dès que `Bash` ou `Monitor` y est (le modèle ne se le voit offrir que si la
  politique l'expose). Les deux portées d'`interrupt` épargnent les tâches de fond.
- **Images (v5)** : un bloc `image` de `TurnInput` devient, dans le message utilisateur, une partie
  `image_url` à URL `data:<type>;base64,…` après le texte joint (l'ordre entre blocs de texte et images n'est pas
  conservé : le texte d'abord). Le transcript (mémoire ou fichier) garde l'image entière, sans masquage (une charge
  base64 n'est pas de la prose). Compaction : les images de la queue gardée restent entières ; celles de la partie
  résumée deviennent `[image <type>]` dans l'invite de résumé (jamais les pixels) et
  `provider_notice { kind: "images_compacted", data: { count } }` le dit. Image d'un résultat d'outil MCP (bloc
  `image` : `mimeType` `image/*` et `data`, ≤ 20 Mo de base64) : le fil OpenAI n'accepte les images que dans un
  message `user`, donc pour un modèle actif AVEC vision le texte du message `tool` porte
  `[image: attached in the next message]` et un message `user` « `[images returned by the tool call(s) <ids>]` » +
  les parties `image_url` suit les résultats ; SANS vision le marqueur `[image content not shown]` reste seul.
  L'événement `tool_result` reste du texte.
- **Outils** : uniquement ceux des serveurs MCP de la session, offerts sous le nom
  `mcp__<serveur>__<outil>` (caractères hors `[A-Za-z0-9_-]` remplacés par `_`, 64 caractères au plus) ;
  `category: mcp`, `canonical` = ce nom. Règle d'exposition : un outil n'est pas offert si un `deny`
  sans argument le vise, si le mode est `plan_only` et qu'il n'est pas `readOnlyHint: true`, ou — en
  exposition stricte (défaut) — si `allow` n'est pas vide et ne le nomme pas (**une liste `allow` est une
  liste d'exposition**). Un appel à un outil non offert reçoit un `tool_result` en erreur, sans
  demande de permission. `readOnlyHint: true` compte comme une lecture pour `decide` (donc exécuté sans
  demande en mode `ask`). `auto_edits` se comporte comme `ask` pour MCP. Transports MCP : stdio
  (`isolated_command`, HOME dédié par instance) et HTTP streamable ; le transport HTTP+SSE historique
  (`McpServerSpec::Sse`) est refusé (`Unsupported { mcp_sse }`).
- **Budgets** : `limits.max_tokens` est un budget de **session**, compté sur l'usage rapporté **facturé plein
  tarif** : entrée non servie par le cache + écritures de cache + sortie ; **les lectures de cache ne comptent pas**
  (facturées une fraction, elles font l'essentiel des jetons d'une longue conversation : 96 % mesurés sur une
  session DeepSeek, ISO5 ; le budget USD les compte au tarif `cache_read_per_mtok`). Usage (estimé à
  4 caractères par jeton si l'endpoint n'en rapporte pas : texte envoyé et reçu, schémas d'outils non
  comptés, donc le réel est plus haut) ; **le budget USD avance aussi sur cette estimation** quand le modèle a un
  prix, et chaque requête ainsi comptée émet `provider_notice { kind: "usage_estimated", data: { estimated:
  true, chars_per_token: 4, tokens, usd } }` ; `done.usage` et `done.cost` ne portent que ce que l'endpoint a
  rapporté. **Défauts** (réglages d'adaptateur dans `NativeConfig`, `SessionSpec` inchangé) : quand le
  `SessionSpec` ne fixe pas la limite, `NativeConfig::new` applique `max_turns` = 50 (`DEFAULT_MAX_TURNS`) et
  **rien d'autre** : ni délai de tour, ni budget de jetons ou USD (parité Claude Code, ISO5 : un tour coupé à
  30 min et une conversation bloquée à 10 M de jetons, lectures de cache comprises, ont été mesurés) ; l'opérateur
  les pose dans `NativeConfig::limits`, le `SessionSpec` gagne toujours. Un budget dépensé arrête chaque tour
  suivant avant sa première requête : la session émet `provider_notice { kind: "session_budget_reached", data:
  { budget: tokens|usd, limit, spent, counted?, requests_this_turn, next_turn_note } }` avant le `done
  budget_exceeded`, et le prochain tour qui s'exécute commence par une ligne `[system]` qui le dit au modèle. Les
  compteurs vivent avec la session : une reprise (`resume`) compte de zéro. Le harnais fonctionne sans fenêtre de contexte
  connue (écart à la ligne `context_window` du tableau). `limits.max_cost_usd` sans prix pour le modèle
  → `Unsupported { cost }` à l'ouverture (A21) ; avec prix, ou endpoint `free`, il est tenu. Dépassement
  → `done { stop_reason: budget_exceeded }`, contrôlé avant chaque requête et avant d'exécuter les
  outils d'une réponse. `max_turns` / `limits.max_tool_iterations` bornent les allers-retours modèle d'un
  tour (`max_turns`).
- **Fin de tour** : une erreur d'endpoint classée est un `done { is_error, error }` (usage et coût
  gardés) et le transcript revient à l'état d'avant le tour ; `error { process_exited }` terminal
  seulement quand un serveur MCP stdio meurt (la session est alors morte : `send_turn` rend la même
  erreur) ; un délai de tour (`turn_timeout_ms`, **seulement s'il est posé** : aucun par défaut) émet
  `provider_notice { kind: "turn_time_limit", data: { limit_ms, elapsed_ms, next_turn_note } }` puis `done {
  subtype: error_timeout, error: timeout { after_ms } }` ; le travail du tour est **gardé** (comme une
  interruption) et le message utilisateur du tour suivant commence par la ligne `[system] Your previous turn was
  stopped after N by the configured turn time limit (L)…` (dans le message, jamais dans le prompt système : le
  préfixe en cache ne change pas). Le délai d'inactivité du flux du modèle (`OpenAiEndpointConfig::idle_timeout`,
  120 s) borne toujours un modèle muet.
  `done.provider_session_id` = identifiant du transcript. Les `tool_result` sont émis à leur fin ; le
  modèle les reçoit dans l'ordre des appels.
- **Transcript** : `ResumeToken { transcript_id }` ; stockage mémoire par défaut, fichiers JSON `0600`
  (répertoire `0700`) en option ; le fichier est expurgé (`agent::redact` par tronçons) : un identifiant
  collé dans un message n'est pas persisté, donc le texte rechargé peut différer du texte envoyé. Le
  raisonnement est conservé (A39), y compris par la compaction (les derniers messages gardés sont
  intacts). Pas de compaction manuelle (le contrat n'en prévoit pas pour le natif).
- **Palier bon marché avant le résumé (CTX3)** : dès que le prompt atteint `stub_ratio` de la fenêtre
  (défaut 0,5), les résultats d'outils **plus vieux que les `keep_tool_rounds` derniers tours** (défaut 6 ;
  un tour = un message assistant porteur d'appels et les résultats qui y répondent) sont remplacés par
  `compaction::STUB_MARKER` (« tool result stubbed to save context — call the tool again if you still need
  it »). Le message reste (même rôle, même `tool_call_id`, même raisonnement) : **seul son texte part**.
  Le passage est **par blocs** (`stub_block`, défaut 4) — un résultat isolé n'achète pas une rupture de
  cache — et **une seule fois par résultat** (un stub est reconnu et jamais retouché). Il est dit au
  conducteur : `provider_notice { kind: "tool_results_stubbed", data: { count, kept_rounds, chars_freed,
  stub } }` ; rien n'est effacé en silence. Ce palier **ne remplace pas** la compaction : sous pression
  réelle, le résumé reste la réponse (une fenêtre que les stubs ne peuvent pas soulager compacte quand
  même), et `before_compaction` reste appelé pour elle. Effet sur le cache : un passage réécrit l'historique
  sous le préfixe, donc `extends_previous=false` **une fois par bloc** — c'est la rupture déclarée, mesurée
  par `tests/native_context.rs` (40 tours d'outils, aucun résumé, ruptures bornées à une par bloc). Les
  images rendues par un outil ne sont pas stubbées ici (elles vivent dans le message utilisateur qui suit les
  résultats) : une session qui en porte beaucoup atteint le résumé, qui les résume en `[image <type>]`.
  Réglage : `compaction_keep_tool_rounds` (0 éteint le palier), `compaction_stub_ratio`,
  `compaction_stub_block` dans les `extensions` de l'instance ; `CompactionConfig.enabled = false` éteint
  les deux paliers.
- **Hors tour** : le natif émet `session_started` sur `out_of_band()`
  dès l'ouverture ; un flux de tour lâché envoie le reste du tour (permissions comprises) hors tour.
  La conformité de `permission_hors_tour` est montée ainsi (`DetachedTurn` dans
  `tests/native_conformance.rs`).
- **Serveurs MCP stdio** : une ligne de plus de 8 Mio (`MAX_LINE_BYTES`) n'est jamais accumulée au-delà de la
  borne : la lecture s'arrête au dépassement, jette le reste de la ligne et répond aux requêtes en attente par une
  erreur `protocol` (même lecteur borné pour Codex et ACP, où la ligne est signalée `malformed`).
- **Un résultat d'outil MCP trop gros est persisté, jamais tronqué en silence** (GROS-1) : au-delà de
  `INLINE_OUTPUT_LIMIT` (30 000 octets, **le seuil de `Bash`**, la même constante que `nexus-tools`), le texte
  entier est écrit `0600` dans le répertoire de sortie de la session (`mcp::session_output_dir`, ajouté au
  périmètre du serveur `nexus` lancé par le harnais, donc relisible par `Read`) et le modèle ne reçoit que les
  2 000 premiers octets, dans la forme `<persisted-output>` de `Bash` ; il relit le fichier par `Read`. Sans
  répertoire (un client monté hors session), la coupe reste au même seuil et se dit. Il n'y a donc qu'UN seuil :
  `nexus-tools/tests/mcp_output_policy.rs` échoue si les deux divergent.
- **Serveurs MCP HTTP** : connexion épinglée sur les adresses validées (`resolve_to_addrs`, résolveur
  injectable `McpConfig::dns_resolver`), nom re-vérifié à chaque requête (`an_http_server_connection_is_pinned_…`,
  `an_http_server_name_that_rebinds_…`, rouges sans épinglage).
- **Non prouvé** : aucun https réel ; `Mcp-Session-Id`
  expiré (404) n'est pas rejoué ; un serveur MCP qui renvoie des requêtes (`sampling`, `roots`) reçoit
  `method not found`.

Écarts constatés à l'implémentation de Codex (`claude-code-sdk-rs/src/providers/codex/`, feature
`provider-codex`, `CodexProvider` / `CodexConfig`) ; **vérifié sur de vrais `codex-cli` 0.160.0 (05/10/2026) et 0.162.1 (18/10/2026, CODEX-163) jusqu’à la
création d’un thread** (poignée de main `initialize`, `initialized` et `thread/start`, dans un `CODEX_HOME`
jetable, sans connexion ni appel de modèle : `tests/codex_real.rs`, ignoré, `NEXUS_REAL_CODEX` ;
`tests/codex_real_schema.rs`, hors ligne ; fichiers réels sous `tests/transcripts/codex/0.160.0/` et `0.162.1/`, dont
`PROVENANCE.md`). Cela a trouvé un bug que le faux exécutable cachait : `sandbox` de `thread/start` est en
**kebab-case** (`workspace-write`), le serveur refusait `workspaceWrite` (`-32600`) ; `turn/start` garde son
objet `sandboxPolicy` en camelCase. **Aucun tour réel, aucun appel d'outil réel, aucune approbation réelle** :
cela exige une connexion, qu'un humain fait (A27) — depuis le 27/10/2026 celle de la machine (`$CODEX_HOME`,
sinon `~/.codex`), partagée par toutes les instances, donc aucun `CODEX_HOME` d'instance à remplir ; le reste est joué
contre `fake_codex` et des transcriptions écrites depuis le README de `codex-rs/app-server` au tag
`rust-v0.130.0` (`tests/transcripts/codex/0.130.0/schema/PROVENANCE.md` liste ce qui n'est PAS établi) :

- **`hooks` = `none`**, pas `command` comme la table de référence : pas d'exécutable relais en v1 (A40) ;
  `SessionHooks` ignoré, `provider_notice { hooks_not_supported }` en tête d'`out_of_band()`.
- **`permission_scopes` = `once`, `session`, `always`** (la table disait `once`, `session`) : chaque
  `permission_ask` n'offre que les portées que le serveur annonce (approbation de commande ou de fichier :
  `once` + `session` ; élicitation MCP : selon `_meta.persist`) ; une portée non offerte répond
  `Unsupported { permission_scope }`. Codex ne réécrit pas l'entrée d'un appel approuvé : `Allow` avec
  `updated_input` répond `Unsupported { permission_updated_input }`.
- **`native_question` = `false`** : aucun `question` n'est émis (repli §5 : le backend synthétise la question,
  réponse par un tour) ; `item/tool/requestUserInput` est expérimental et jamais activé.
- **`subagents` = `separate_thread`** : `parent` = identifiant du fil enfant (`collabToolCall`) ; la livraison à
  ce client des événements du fil enfant n'est PAS vérifiée.
- **`context_window`** : celle de la configuration (`configured`), sinon `None` ; la fenêtre rapportée par le
  serveur n'entre pas dans les capacités figées.
- **`cost`** : `unknown` par défaut, `free` ou `priced` selon la configuration, jamais `reported` (jetons
  seuls, A40). `done.usage` = différence du cumul `total` de `thread/tokenUsage/updated` entre le début et la
  fin du tour (l'usage rejoué après `thread/resume`, avant `turn/started`, n'est pas celui du tour) ;
  `input_tokens` exclut les jetons en cache (`cache_read_tokens`), comme pour Claude Code.
- **Politique** (§6) : `ask` et `auto_edits` → `on-request` + `workspaceWrite` ; `plan_only` → `on-request` +
  `readOnly` ; `trust` → `never` + `workspaceWrite`, jamais `dangerFullAccess`. `set_policy_mode` et `set_model`
  agissent au tour suivant (surcharges collantes de `turn/start`). La politique neutre s'applique d'abord
  localement aux demandes d'approbation (un `deny`, `plan_only` pour un non-lecture : refus sans demander ;
  un `allow`, `auto_edits` pour une édition : accord) ; ce qu'un outil fait sans demander n'est pas vu par les
  motifs (`provider_notice { policy_patterns_partial }`).
- **Limites** : `limits.turn_timeout_ms` tenu (`done { error: timeout }`) ; `max_turns`, `max_tokens`,
  `max_cost_usd`, `max_tool_iterations` → `Unsupported { limits }` à l'ouverture.
- **Fin de tour** : `turn/completed { failed }` → `done { is_error, error }` (`codexErrorInfo`, noms RÉELS du
  schéma 0.162.1 — `codex app-server generate-json-schema`, définition `CodexErrorInfo` — comparés SANS CASSE
  pour accepter aussi les rejeux PascalCase : `contextWindowExceeded` → `context_too_small` ; `usageLimitExceeded` /
  `sessionBudgetExceeded` / `rateLimitExceeded` → `rate_limited` ; `serverOverloaded` / `flexUnavailable` →
  `overloaded` ; `httpConnectionFailed` / `responseStreamConnectionFailed` / `responseStreamDisconnected` /
  `responseTooManyFailedAttempts` (objets portant `httpStatusCode`) → `endpoint_unreachable` ; `unauthorized` →
  `unauthorized` ou `auth_required` ; `badRequest` → `invalid_request` ; `cyberPolicy` /
  `misalignmentPolicyViolation` → `refused` ; `sandboxError` / `internalServerError` / `tooManyDenials` /
  `threadRollbackFailed` → `protocol`). `other`, un nom inconnu ou absent : si la `message` porte le corps HTTP
  brut du fournisseur (`{"type":"error","status":400,…}`), son `status` décide (400 → `invalid_request` avec le
  corps conservé, 401/403 → `unauthorized`, 429 → `rate_limited`, 503/529 → `overloaded`, autre 5xx →
  `endpoint_unreachable`), sinon `protocol`. `error { process_exited }` terminal seulement quand le processus
  meurt (la session est alors morte).
- **Processus** : un `codex app-server` (sans sous-commande : transport stdio par défaut, `--listen stdio://`, mesuré
  sur 0.162.1) par session — jamais le daemon partagé (`codex app-server daemon`, paquet 0.163.0) ni `codex
  app-server proxy --sock …`, dont le protocole est NON VÉRIFIÉ (une ligne `initialize` par le proxy n'obtient
  aucune réponse) —, lancé par `isolated_command` (liste blanche d'environnement,
  `CODEX_HOME` et `CODEX_API_KEY` posés explicitement) ; `CODEX_HOME` persistant, par défaut celui de la
  **machine** (`$CODEX_HOME`, sinon `~/.codex`) — le `codex login` d'un terminal vaut alors pour toutes les
  instances ; un home propre à l'instance reste possible (extension `codex_home`), créé `0700` ;
  serveurs MCP de la session par `-c mcp_servers.<nom>.…` (jamais de secret sur argv : `env_vars`,
  `bearer_token_env_var`, `env_http_headers` par nom de variable) ; `close` tue le processus **et ses
  descendants** (groupe de processus et table des processus).
- **Variables MCP générées** (`NEXUS_MCP_<NOM>_BEARER`, `…_HEADER_<n>`) : le nom est replié en `[A-Z0-9_]` ; deux
  serveurs dont les noms se replient pareil (`a-b` / `a_b`), ou un serveur stdio qui poserait lui-même la même
  variable, sont refusés (`invalid_request`) au lieu de se partager le secret de l'autre.
- **`open` / `resume`** contrôlent la version comme `health()` : < `MIN_APP_SERVER_VERSION` →
  `Unsupported { app_server }`, avant toute résolution de clé ou tout lancement du serveur.
- **`health()`** : `codex --version`, puis la connexion, puis (CODEX-163) un `codex app-server` jetable qui doit
  répondre à `initialize` (tué aussitôt ; ni `initialized`, ni thread, ni appel de modèle, ni clé dans son
  environnement ; il crée le `CODEX_HOME` (de l'instance, ou celui de la machine) s'il manque, le vrai serveur refusant un `CODEX_HOME`
  absent) ; sans réponse → `Unavailable` typé (`process_exited`, `timeout`, `protocol`) avec la version et
  la raison, au lieu d'un « sain » qu'ouvrir une session démentirait ; version < `MIN_APP_SERVER_VERSION` (0.130.0) → `Unavailable`,
  `error: Unsupported { app_server }` ; binaire absent → `cli_not_found` ; ni clé configurée, ni
  `<CODEX_HOME>/auth.json`, ni `codex login status` sorti 0 → `auth_required` avec `login_hint` = `codex login`
  (home de la machine) ou `CODEX_HOME=<dir> codex login` (home propre), jamais exécutée (A27).
- **Non vérifié** : un tour réel (connexion humaine requise, A27) ; la forme de `thread/tokenUsage/updated`, `_meta` de l'élicitation MCP et
  la réponse d'une approbation persistante, `-c` avant `app-server`, `CODEX_API_KEY` lue par `app-server`.

Écarts constatés à l'implémentation d'ACP (`claude-code-sdk-rs/src/providers/acp/`, feature `provider-acp`,
`AcpProvider` / `AcpConfig`, client générique de l'Agent Client Protocol, protocole version 1) ; **aucune session
réelle** : opencode (`opencode acp`) et Gemini CLI n'ont PAS été exécutés, tout est joué contre `fake_acp` et des
transcriptions écrites depuis les pages publiques d'`agentclientprotocol.com`
(`tests/transcripts/acp/1/schema/PROVENANCE.md` liste ce qui n'est PAS établi) :

- **`command` obligatoire** (programme + arguments) ; un argument qui ressemble à un secret est refusé
  (`invalid_request`, rien de répété) ; `env_inherit` (noms) + `env` explicite de l'instance + `SessionSpec::env.set`
  sur une liste blanche ; `cost_basis` `unknown` / `free` / `priced` (jamais `reported` : jetons seuls, quand l'agent
  en donne, A40).
- **`resume` = `agentCapabilities.loadSession`**, **appris** par `health()` (ou par le dernier `open`) : `capabilities()`
  est synchrone et lit ce qui a été appris, `false` tant que rien ne l'a été (écart à la table, qui disait « selon
  `loadSession` »). Sans `loadSession` : `resume()` → `Unsupported { resume }`. L'historique que l'agent rejoue à
  `session/load` est écarté (`provider_notice { history_replayed }`).
- **`images`** suit `promptCapabilities.image` du handshake de cette session (v11, source `reported`) ;
  les blocs sortants sont `image{mimeType,data}` (base64 sans préfixe data URI).
  La validation MIME/base64/5 MiB se fait avant tout envoi. **`thinking`** = `AcpConfig::thinking` ou un
  `agent_thought_chunk` déjà vu par ce provider (ACP n'a aucun indicateur de capacité pour cela) ; un chunk de
  réflexion non déclaré est écarté avec `provider_notice { thinking_not_declared }`.
- **`permission_scopes` = `once`, `always`** ; chaque `permission_ask` n'offre que les portées pour lesquelles l'agent
  publie une option `allow_once` / `allow_always` ; `session` et une portée non offerte répondent `Unsupported
  { permission_scope }`. Un refus choisit `reject_once`, sinon `reject_always`, sinon répond `cancelled`. `Allow` avec
  `updated_input` → `Unsupported { permission_updated_input }`.
- **`hooks` = `none`**, `subagents` = `none`, `compaction_signal`, `background_tasks`, `tool_cancel`, `native_question`
  = non ; `sandbox` = `none` (information : `trust` s'ouvre ; à chaud il passe par un mode que l'agent publie, sinon `Unsupported { set_policy_mode }`) ;
  `tools` oui (ceux de l'agent) ; `per_session_mcp` oui par défaut : `mcpServers` de `session/new` / `session/load` (env et en-têtes en tableaux `{name, value}`, dans
  ce JSON seulement ; HTTP / SSE selon `mcpCapabilities`, sinon `Unsupported { mcp_http | mcp_sse }`).
- **Agent qui refuse les serveurs MCP par session** (`openclaw acp`, 2026.9.x : `-32603 Internal error`, le texte « does not
  support per-session MCP servers » dans `data.details`, lu dans son code publié, NON exécuté) : `AcpConfig::per_session_mcp
  = false` le déclare d'avance (`per_session_mcp: false`, une session à qui l'on donne un serveur → `Unsupported
  { per_session_mcp }` avant tout lancement). Sinon le refus est **appris** : `session/new` (ou `session/load`) est
  redemandé UNE fois sans serveurs, la session s'ouvre et le dit (`provider_notice { mcp_servers_refused }`, serveurs
  `refused` dans `session_started`, `per_session_mcp: false` dans ses capacités : celles de CETTE session, calculées d'après SA poignée de main ; une session ouverte en même temps qui a gardé ses serveurs dit toujours `true`), puis ce provider répond
  `per_session_mcp: false` et refuse un serveur comme ci-dessus. Appris **en mémoire** seulement, par valeur
  d'`AcpProvider` (partagé par ses processus d'agent, perdu au redémarrage de l'hôte ou à la reconstruction de
  l'instance) ; un hôte qui doit s'en souvenir le garde lui-même (les capacités de la session le disent). Un autre
  refus n'est pas redemandé.
  `RpcError::detail` garde le texte de `data` (`details`, `message` ou chaîne) ; il est **lu par la classification au même
  titre que `message`** (rouge au préalable), puis affiché dans l'erreur `protocol`. Le limiteur de création de session
  d'OpenClaw (`-32603 Internal error`, `retry after 3s.` dans `data.details`) donne ainsi `rate_limited { retry_after_ms:
  Some(3000) }` — et non `protocol` —, avec un nouvel essai possible côté appelant.
- **`context_window`** : celle de la configuration (`configured`), sinon `None`. **`set_model_live` = non** :
  `session/set_model` est instable, `set_model` → `Unsupported { set_model_live }` ; `SessionSpec::model` n'est
  qu'une étiquette de `done.model` et du prix (`provider_notice { model_not_applied }`).
- **Politique** (§6) : `set_policy_mode` = `session/set_mode` quand l'agent publie un mode qui correspond
  (`policy.native_mode` exact, sinon les ids conventionnels `plan` / `ask` / `acceptEdits` / `bypassPermissions`…),
  sinon `Unsupported { set_policy_mode }` ; la politique neutre s'applique aussi localement aux demandes de permission
  (`provider_notice { permission_allowed_by_policy | permission_denied_by_policy }`).
- **Refusés à l'ouverture** : `limits.max_*` et `max_turns` (`Unsupported { limits }` ; `turn_timeout_ms` tenu),
  `system_prompt` (`Unsupported { system_prompt }`), `extra_dirs` (`Unsupported { extra_dirs }`).
- **Événements** : `kind` ACP → `category` (`read`→read, `edit`/`delete`/`move`→edit, `execute`→command, `search`→search,
  `fetch`→web, autres→other) ; `canonical` = `mcp__<serveur>__<outil>` quand le titre est `<serveur>_<outil>` d'un serveur
  MCP de la session (nommage d'opencode), sinon `Read` / `Edit` / `Bash` / `Grep` / `WebFetch` par `kind` ; `plan` →
  `provider_notice { plan }` (aucun événement neutre de plan) ; `stopReason` : `end_turn` → `completed`, `max_tokens`,
  `max_turn_requests` → `max_turns`, `refusal` → `done { refusal }` sans `is_error` (comme le natif), `cancelled` →
  `interrupted` ; une erreur JSON-RPC de `session/prompt` → `done { is_error, error }` classé (`-32000` → `auth_required`,
  message **ou détail `data`** `rate limit` → `rate_limited` (`retry_after_ms` lu de `retry after <N>s`, sinon `None`),
  `overloaded` → `overloaded`…) ; `error { process_exited }` terminal seulement
  quand le processus meurt.
- **Annulation** : `interrupt` répond `cancelled` à chaque permission en attente puis envoie la notification
  `session/cancel` ; le tour finit quand l'agent répond `cancelled`. Le client n'annonce ni `fs` ni `terminal` : toute
  requête `fs/*` / `terminal/*` de l'agent reçoit `-32601` (method not found).
- **Authentification** : `authMethods` est lu, jamais utilisé (PO n'appelle jamais `authenticate`) ; `session/new` refusé
  par `-32000` → `AuthRequired { login_hint }` (`login_hint` de la configuration, sinon une phrase nommant les méthodes) ;
  `health()` n'essaie `session/new` que si `authMethods` n'est pas vide (il crée puis jette une session vide).
- **Processus** : un agent par session, lancé par `isolated_command` ; `close` tue le processus **et ses descendants**
  (groupe de processus et table des processus). Le transport est une copie adaptée de celui de Codex (non factorisée).
- **Non vérifié** : tout le protocole (aucune session réelle) ; en particulier `usage` du résultat de prompt et
  `usage_update` (instables), les ids de modes, `-32000` comme code d'`auth_required`, les arguments de lancement
  d'opencode / Gemini CLI, `env` / `headers` en tableaux chez un agent réel, le nommage `serveur_outil` d'opencode.


## 6. `ToolPolicy` (A8)

```rust
pub enum PolicyMode { PlanOnly, Ask, AutoEdits, Trust }           // ordre croissant de permissivité
pub struct ToolPolicy { pub mode: PolicyMode, pub native_mode: Option<String>,
                        pub allow: Vec<ToolPattern>, pub deny: Vec<ToolPattern> }
pub struct ToolPattern { pub tool: String, pub arg: Option<String> } // glob `*` sur le nom et sur l'argument
```

- JSON : `{"mode":"ask","allow":["Read","Bash(git *)"],"deny":["mcp__po__admin"]}`. Un motif se
  (dé)sérialise en chaîne ; la syntaxe Claude `Outil(glob)` est la forme d'entrée et de sortie.
  `Bash(git:*)` (ancienne forme) est accepté et normalisé en `Bash(git *)`.
- Décision locale (`policy.decide(tool, arg) -> allow | ask | deny`), utilisée par le harness natif
  et par les replis : `deny` l'emporte toujours ; puis `allow` ; puis le mode — `trust` → allow ;
  `auto_edits` → allow pour les catégories `read | search | edit`, ask sinon ; `ask` → allow pour
  `read | search`, ask sinon ; `plan_only` → allow pour `read | search`, deny sinon (une entrée `allow` ne lève pas le mode plan). **Motif malformé ou
  mode inconnu → erreur à la construction (`invalid_request`), jamais ignoré** : une entrée `deny`
  perdue élargirait la politique en silence. Un `deny` à argument face à un appel dont l'argument
  est inconnu s'applique (échec fermé).
- `child.restrict(&parent)` est monotone (A17) : mode = le moins permissif des deux ; `deny` =
  union ; `allow` = motifs de l'enfant couverts par un motif du parent (tous si le parent est
  `trust`). `restrict` est idempotent et `a.restrict(&p).is_within(&p)` est toujours vrai.
- `native_mode` : valeur exacte du provider quand l'appelant la connaît (chaînes héritées du
  frontend, A43). L'adaptateur qui la reconnaît l'applique ; les autres l'ignorent.

Correspondance Claude Code (six modes du CLI + `default` hérité) :

| Mode natif | → neutre | neutre → natif émis |
|---|---|---|
| `default` (hérité), `manual` | `ask` | `ask` → `default` (inchangé tant que la façade doit rester identique octet pour octet) |
| `acceptEdits` | `auto_edits` | `auto_edits` → `acceptEdits` |
| `auto` | `auto_edits` (`native_mode: "auto"`) | — (seulement par `native_mode`) |
| `dontAsk` | `ask` (`native_mode: "dontAsk"`) | — (seulement par `native_mode`) |
| `plan` | `plan_only` | `plan_only` → `plan` |
| `bypassPermissions` | `trust` | `trust` → `bypassPermissions` |

Codex : `ask` → `approvalPolicy: on-request` + `sandbox: workspaceWrite` ; `auto_edits` →
`on-request` + `workspaceWrite` (éditions dans l'espace de travail sans demande) ; `plan_only` →
`on-request` + `readOnly` ; `trust` → `never` + `workspaceWrite` (jamais `dangerFullAccess` en v1).
ACP : `session/set_mode` quand l'agent publie des modes, sinon `Unsupported`.

## 7. `ProviderError` (A10)

`#[serde(tag = "kind", rename_all = "snake_case")]`, `#[non_exhaustive]`, `Clone`, `thiserror`.

| Variante (`kind`) | Champs | `retryable()` | HTTP côté backend (A29) |
|---|---|---|---|
| `cli_not_found` | `program` | non | 503 |
| `auth_required` | `login_hint: Option<String>` | non | 401 |
| `credentials_locked` | — | non (pas de repli vers un autre provider, A26) | 423 |
| `unauthorized` | — | non | 401 |
| `endpoint_unreachable` | `detail` | oui | 502 |
| `model_no_tools` | `model` | non | 422 |
| `context_too_small` | `needed: Option<u64>`, `available: Option<u64>` | non | 422 |
| `rate_limited` | `retry_after_ms: Option<u64>`, `resets_at_ms: Option<u64>` (v9 : l'instant où la limite se lève, quand le provider le dit : dernier `rate_limit_event` / `account/rateLimits/updated` refusant le compte, `Retry-After` ou `x-ratelimit-reset-*` d'un 429 HTTP) | oui | 429 |
| `overloaded` | — | oui | 503 |
| `timeout` | `after_ms: u64` | oui | 504 |
| `process_exited` | `code: Option<i32>` | non | 502 |
| `protocol` | `detail` | non | 502 |
| `unsupported` | `capability` | non | 501 |
| `turn_in_progress` | — | non | 409 |
| `invalid_request` | `detail` | non | 400 |
| `closed` | — | non | 410 |
| `model_protocol_mismatch` | `harness`, `provider`, `protocol`, `accepts: Vec<String>` | non | 422 |

Règles : `detail` passe par `agent::redact()` avant construction (en-têtes d'autorisation, valeurs
de `Secret` enregistrées, URL avec identifiants) ; **jamais d'identifiant dans un message
d'erreur**, corps HTTP tronqué à 512 octets. `From<SdkError> for ProviderError` vit dans
`providers/claude_code/` : `CliNotFound → cli_not_found`, `Timeout → timeout`,
`ProcessExited → process_exited`, `NotSupported → unsupported`, le reste → `protocol`. La
classification des erreurs Anthropic (`overloaded`, `rate_limited`, « prompt is too long » →
`context_too_small`, 401 → `unauthorized`) est faite par l'adaptateur Claude Code à partir du texte
du résultat quand `is_error`, et non par le backend : elle est portée par **`done.error`** (le tour
se termine par `done`, pas par `error`, pour ne perdre ni usage, ni coût, ni durée). Le backend
décide de réessayer sur `done.error.retryable()` comme il le fait aujourd'hui sur le texte.

## 8. `ResumeToken` (A3)

```rust
pub struct ResumeToken { kind: ProviderKind, version: u32, data: serde_json::Value }
```

Opaque : seul le provider émetteur lit `data`. Sérialisé en une chaîne JSON compacte par
`to_wire()` / `from_wire()` (`{"k":"claude_code","v":1,"d":{…}}`), persistée telle quelle sur la
session (`ChatSession.resume_token`). `resume()` avec un jeton d'un autre `kind` →
`invalid_request`. Contenu par provider (informatif, non contractuel) : Claude Code
`{"session_id"}` ; natif `{"transcript_id"}` ; Codex `{"thread_id"}` ; ACP `{"session_id"}`.
Migration : `ResumeToken::claude_code_session(id)` construit un jeton à partir d'un
`cli_session_id` déjà persisté. Une reprise ne re-résout jamais le provider (A16).

## 9. Concurrence (A13)

- **Un seul tour à la fois.** `send_turn` pendant un tour actif → `Err(TurnInProgress)`. Aucune
  file, aucune interruption implicite : la file d'attente reste côté backend.
- Le tour est « actif » de l'acceptation de `send_turn` jusqu'à l'émission de l'événement terminal
  (pas jusqu'à la fin de la consommation du flux). Lâcher le flux (`drop`) n'interrompt pas le
  tour : les événements restants sont redirigés vers `out_of_band()`.
- **Exactement une destination par événement.** Pendant un tour, tout va dans le flux du tour ;
  hors tour, tout va dans `out_of_band()` (permission levée par un sous-agent ou un outil de fond,
  `background_tasks`, `task_update`, `compaction`, `session_started` précoce, `provider_notice`).
- `out_of_band()` : un seul consommateur ; premier appel `Some`, suivants `None`. Tampon borné
  (1024) ; au débordement les plus anciens sont perdus et un `provider_notice { kind: "lagged",
  data: { "dropped": n } }` est émis — jamais silencieux.
- `answer_permission` / `answer_question` : appelables depuis n'importe quelle tâche, pendant ou
  hors tour. Identifiant inconnu ou déjà répondu → `invalid_request`.
- `close()` est idempotent ; après `close`, toute méthode rend `Closed`. Un flux de tour en cours
  reçoit `error { closed }`.

## 10. Annulation (A6)

| Opération | Effet | Événements attendus |
|---|---|---|
| `interrupt(turn_and_tools)` | fin du tour + arrêt des outils en cours | `tool_result` en erreur pour chaque outil coupé (si le provider les émet), puis `done { stop_reason: interrupted }` |
| `interrupt(turn_only)` | fin du tour, tâches de fond épargnées | `done { stop_reason: interrupted }` |
| `cancel_tools(all)` | arrêt des outils en cours, **tour préservé** | `tool_result { is_error: true }` puis le tour CONTINUE jusqu'à son `done` normal |
| `cancel_tools(task { id })` | arrêt d'une tâche de fond | `background_tasks` sans la tâche (ou `status: killed`) |

`interrupt` hors tour → `Ok` avec `turn_interrupted: false`. Le suivi par PID (descendants du CLI,
`pgrep`, signal au sous-arbre) est un détail de `providers/claude_code/` ; le contrat ne porte que
`ProcessDiagnostic`, optionnel. Le natif annule par jeton d'annulation ; Codex et ACP n'ont que
`interrupt` (`tool_cancel: false`).

## 11. Identifiants et environnement (A11, A33)

```rust
pub struct Secret(/* privé */);            // ni Debug utile, ni Display, ni Serialize ; zéroïsé au drop
impl Secret { pub fn expose(&self) -> &str }
pub enum CredentialRef { Vault(String), Env(String), None } // "vault:<nom>" | "env:<VAR>" | "none"
#[async_trait]
pub trait CredentialResolver: Send + Sync {
    /// `instance` = id de l'instance qui demande (grant `Provider(instance)`, A26).
    async fn resolve(&self, instance: &str, reference: &CredentialRef)
        -> Result<Option<Secret>, ProviderError>; // vault verrouillé → CredentialsLocked
}
```

Le backend fournit le résolveur (vault) ; nexus fournit `EnvCredentialResolver` (références `env:`
et `none` seulement, `vault:` → `CredentialsLocked`). Un identifiant n'est jamais stocké dans une
config d'instance : seulement sa référence. `Debug` de `Secret` imprime `Secret(<redacted>)`.

Lanceur unique `transport::spawn::isolated_command(program, &EnvPolicy)` — **`Command::new` est
interdit dans `providers/`** (test de garde par recherche textuelle) :

- `env_clear()` puis liste blanche de base : `PATH, HOME, USER, LOGNAME, SHELL, LANG, LC_ALL,
  LC_CTYPE, TERM, TMPDIR, TZ, SSL_CERT_FILE, SSL_CERT_DIR, NODE_EXTRA_CA_CERTS, HTTP_PROXY,
  HTTPS_PROXY, NO_PROXY` (et minuscules), `SYSTEMROOT, COMSPEC, PATHEXT, APPDATA, LOCALAPPDATA,
  USERPROFILE, TEMP, TMP` sous Windows ; plus, pour Claude Code seulement : `ANTHROPIC_*`,
  `CLAUDE_*`, `AWS_*`/`GOOGLE_*`/`VERTEX_*` listés nommément par l'instance (Bedrock/Vertex) ; plus
  `EnvSpec.inherit` ; puis `EnvSpec.set`.
- `HOME` dédié par instance pour tout provider hors Claude Code (Claude garde le `HOME` réel : son
  authentification y vit). Natif : un répertoire temporaire par serveur MCP. **Codex** :
  `<CODEX_HOME>/home` quand l'instance a son propre home, sinon
  `<données>/nexus/codex/<instance>/home` — jamais un répertoire dans le `~/.codex` de l'utilisateur —, créé
  `0700` à l'ouverture. **ACP** : `AcpConfig::home` (défaut
  `<répertoire de données>/nexus/acp/<instance>/home`, extension de registre `acp_home`), créé `0700`
  avant le lancement ; un humain s'y connecte avec `HOME=<ce répertoire> <agent> login`. Avant le
  05/10/2026, Codex et ACP tournaient avec le `HOME` réel : écart relevé par la suite de sécurité
  (§11.1), pas par un test propre au provider.
- `Debug` d'une configuration d'instance : les NOMS des variables d'environnement s'affichent, jamais
  leurs valeurs (`CodexConfig::env_set`, `AcpConfig::env`) ; même règle que `EnvSpec`.
- Secrets MCP hors argv : la configuration MCP est écrite dans un fichier `0600` d'un répertoire
  `0700`, passé par chemin (`--mcp-config <fichier>`), supprimé à la fermeture de la session.
- Compatibilité : `ClaudeCodeOptions` (ancien chemin, clients directs) garde l'héritage complet
  **par défaut** tant que le backend n'a pas migré (`EnvPolicy::InheritAll`) ; `ClaudeCodeProvider`
  et tous les autres providers utilisent `EnvPolicy::Allowlist` par défaut.

### 11.1 Scénarios de sécurité obligatoires (A32, A33, A35)

> **Décision du 2026-10-07 — un provider tiers se comporte comme Claude Code.** `trust` est un mode
> comme les autres : aucun provider ne le refuse faute de bac à sable (`Capabilities.sandbox` informe
> l'utilisateur, il ne verrouille rien). Un provider qui ne peut pas l'honorer le dit avec son propre
> refus typé. Le scénario `trust_without_sandbox` (A35) est retiré ; la suite de conformité échoue
> désormais si un provider répond `Unsupported { sandbox }` à `trust`.

`testkit::security` — derrière la feature `testkit`, joué par `tests/agent_security.rs` contre CHAQUE
provider livré et contre un provider volontairement fautif. Contrairement à la suite de conformité
(§5), **aucune capacité ne dispense d'un scénario** : une cible qui ne peut pas être montée est un
échec, pas un succès.

| Scénario | Règle |
|---|---|
| `unknown_policy_refused` | un mode inconnu, un motif mal formé ou une politique au-dessus de son plafond sont refusés, jamais lus comme « autoriser » |
| `isolation_env` | aucune variable de l'hôte n'atteint l'enfant ; un tiers a un `HOME` qui n'est pas celui de l'hôte |
| `argv_sans_secret` | la valeur secrète n'est nulle part sur la ligne de commande |
| `erreur_sans_identifiant` | la valeur secrète n'est dans aucun `Debug`, aucune erreur (`Display`, `Debug`, JSON), aucun événement |
| `outil_hors_profil_refuse` | le harnais natif n'exécute jamais un outil hors du profil de la session (compteur du serveur MCP factice à 0) ; seul scénario qui peut valoir « sans objet », pour un provider qui n'exécute aucun outil lui-même |

**Rouge d'abord.** `every_scenario_is_red_against_the_faulty_provider` exige une violation de
chaque scénario contre un provider qui hérite l'environnement, écrit le secret sur argv, le laisse
dans un `Debug` et dans une erreur, et ignore un plafond ;
`each_scenario_names_the_fault_it_found` exige que chacun soit rouge pour SA raison (un premier jet
passait pour une mauvaise raison : le provider fautif refusait les serveurs MCP et ne s'ouvrait
jamais). Les constructeurs `ProviderError::invalid/protocol/unreachable` masquent déjà les valeurs de
forme clé (A10) : la fuite d'erreur se simule en construisant la variante.

**Ce que cela ne prouve pas** : rien n'a parlé à un vrai Codex, un vrai agent ACP ou un vrai
endpoint de modèle ; chaque provider est observé par son faux exécutable, qui enregistre ce que
l'enfant a reçu.

## 12. `ModelEndpoint` (A2)

```rust
#[async_trait]
pub trait ModelEndpoint: Send + Sync {
    fn id(&self) -> &str;                                   // id d'instance
    async fn health(&self) -> ProviderHealth;
    async fn models(&self) -> Result<Vec<ModelInfo>, ProviderError>;
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionStream, ProviderError>;
    async fn probe(&self, model: &str) -> Result<EndpointProbe, ProviderError>; // sonde d'outil, A30
    async fn probe_images(&self, _model: &str) -> Option<bool> { None }         // v5 : vision seule
}
pub type CompletionStream = Pin<Box<dyn Stream<Item = Result<CompletionChunk, ProviderError>> + Send>>;
```

- `CompletionRequest { model, messages: Vec<ChatMessage>, tools: Vec<ToolSpec>, max_tokens,
  temperature, parallel_tool_calls: Option<bool>, stream: bool }` ; `ChatMessage { role: system |
  user | assistant | tool, content: Option<String>, images: Vec<ImagePart { media_type, data_base64 }>
  (v5, absent si vide), reasoning: Option<String>, tool_calls, tool_call_id }` ; un message avec images
  part sur le fil en liste de parties (`text` puis `image_url` à URL `data:`).
- `CompletionChunk` : `text(String) | reasoning(String) | tool_call(ToolCallChunk { id, name,
  arguments: String /* JSON entier, assemblé */ }) | usage(Usage) | finish(FinishReason)`. Des
  appels d'outils entiers ou fragmentés donnent le même `tool_call` (A39).
- `EndpointProbe { tools: bool, parallel_tools: Option<bool>, reasoning_field: Option<String>,
  context_window: Option<u64>, images: Option<bool> (v5), checked_at_ms }`, mise en cache par (instance,
  modèle). `images` : catalogue, sinon sonde d'un pixel (`vision_probe`), sinon déclaration (`vision`) ;
  `None` = inconnu. `probe_images(model)` répond la même chose pour un modèle sans outils (la sonde d'outil a
  échoué) ou jamais sondé. Sonde d'un pixel (une requête : un PNG 1×1 en `image_url`, `max_tokens: 16`, sans
  outils) : une complétion = vision ; un refus de la requête (400) qui nomme l'image ET un défaut de prise en
  charge (« image_url is only supported by certain models », « does not support image input », « Unknown part
  type: image_url », « vision capability », « not multimodal ») = pas de vision ; tout le reste (autre 400, dont
  « invalid image » / « image too small » d'un serveur qui lit les images, 401, 429, 5xx, délai) = inconnu.
- Quirks = drapeaux d'instance (`EndpointQuirks`) : `echo_reasoning_with_tools` (DeepSeek),
  `omit_tool_choice` (Ollama), `explicit_parallel_tool_calls: Option<bool>` (llama-server, NIM),
  `reasoning_field: reasoning_content | reasoning` (vLLM), `fold_late_system` (message système
  tardif replié dans `system`), `tool_args_as_object`, `vision_probe` (v5, défaut non : l'opérateur choisit de
  payer la requête), `vision: Option<bool>` (v5, déclaration). Préréglages : `deepseek`, `vllm`, `ollama`,
  `llama_server`, `nim`, `generic`.
- Table de prix UNIQUE (`model::pricing::PriceTable`, A1) : coût = usage × prix, `None` sans prix.
- HTTP : `reqwest` derrière la feature `provider-native` ; redirections désactivées ; identifiant
  résolu par rappel à chaque requête, jamais stocké.
- Écarts constatés à l'implémentation (`claude-code-sdk-rs/src/model/`, feature `provider-native`) :
  `CompletionChunk` est sérialisé en `{"type","data"}` (variantes tuple) ; l'ordre émis est texte et
  raisonnement, puis `tool_call`, puis `usage`, `finish` en dernier ; `Usage.input_tokens` compte les
  jetons **hors cache** (le cache lu est dans `cache_read_tokens`) pour que `PriceTable` multiplie sans
  double compte ; `PriceTable::cost(model, usage, basis) -> Cost` (`usd: None` sans prix) ;
  `EndpointGuard` ajoute `allow_private_network` (défaut `false`, absent d'A36 : un vLLM sur LAN en a besoin ;
  n'ouvre pas le lien-local ni `http` hors boucle locale) ; aucune connexion ne passe par un proxy (il
  résoudrait lui-même le nom) ; un 404 est `invalid_request` (pas de variante « modèle absent ») ;
  `EndpointProbe.parallel_tools` reprend le drapeau déclaré (`explicit_parallel_tool_calls`), il n'est pas
  mesuré ; `CompletionRequest.stream = false` est réservé (le fil est toujours en flux).

### 12.1 `AnthropicEndpoint` : l'API Messages dans le natif (CTX5)

Second `ModelEndpoint`, à côté d'`OpenAiEndpoint` : `model::anthropic` (HTTP) et `model::anthropic_wire`
(pur). Mêmes garanties A36 (garde, épinglage, ni proxy ni redirection, clé résolue à chaque requête et
masquée des erreurs).

- Fil : `POST {base}/v1/messages` en flux SSE (`message_start`, `content_block_start|delta|stop`,
  `message_delta`, `message_stop`, `ping`, `error`), en-tête `anthropic-version: 2023-06-01`. Une base qui
  finit déjà par `/v1` n'en reçoit pas un second. Sans endpoint : `https://api.anthropic.com`.
- Clé : `x-api-key` (`AnthropicAuth::ApiKey`, l'API d'Anthropic) ou `Authorization: Bearer`
  (`AnthropicAuth::Bearer`, une passerelle). La valeur vient du `CredentialResolver`, jamais de la
  configuration.
- Transcription : système de tête → `system` (un bloc) ; système tardif → bloc `<system-reminder>` côté
  utilisateur ; images → blocs `image` base64 ; `tool` → `tool_result` ; blocs consécutifs d'un même côté =
  un message (résultats d'outils d'abord, puis les images qu'un outil a rendues) ; aucun bloc vide.
- **Trois points `cache_control: {"type": "ephemeral"}`** : dernière définition d'outil, bloc système,
  dernier bloc du dernier message (jamais un bloc de raisonnement). Trois des quatre permis.
  `wire_messages` (l'empreinte de l'historique du journal de requêtes) les omet : le marqueur qui avance
  n'est pas une réécriture. Extension `anthropic_prompt_cache: false` pour les retirer.
- **Raisonnement** : `thinking_delta` → `reasoning`, `signature_delta` gardé ; un message qui a raisonné
  émet `CompletionChunk::Echo(WireEcho { protocol: "anthropic_messages", content })` avant `usage` : ses
  blocs dans l'ordre, signature comprise. La boucle le range dans `ChatMessage.wire_echo` (champ ajouté,
  absent si vide) et le fil le renvoie **tel quel** ; sans écho (ou si ses `tool_use` ne sont plus ceux du
  message), le message est rebâti de ses champs et le raisonnement non signé n'est pas renvoyé. Après une
  réécriture de l'historique (bouchons CTX3, résumé de compaction), `model::forget_echoed_reasoning` retire
  les blocs de raisonnement des échos : un bloc rejoué après une modification de ce qui le précède est
  refusé par l'API. Au repos, l'écho est masqué comme le contenu ; si le masquage touche un bloc, l'écho perd
  son raisonnement (un texte masqué ne correspond plus à sa signature). La copie d'affichage n'a pas d'écho.
- `thinking` envoyé : l'extension `anthropic_thinking` (objet avec `type`, p. ex. `{"type": "adaptive"}`),
  sinon rien (le défaut du modèle). `max_tokens` requis : celui de la requête, sinon 32 000.
  `parallel_tool_calls: false` → `tool_choice: {type: auto, disable_parallel_tool_use: true}`.
- Fins : `end_turn`/`stop_sequence` → `stop`, `max_tokens`/`model_context_window_exceeded` → `length`,
  `tool_use` → `tool_calls`, `refusal` → `content_filter`, le reste → `other`. Événement `error` :
  `overloaded_error` → `overloaded`, `rate_limit_error` → `rate_limited`, `authentication_error` /
  `permission_error` → `unauthorized`, « prompt is too long » → `context_too_small`.
- Usage : `input_tokens` (hors cache), `cache_read_input_tokens`, `cache_creation_input_tokens` repris
  tels quels ; la taille de prompt que la boucle retient compte les trois.
- Sonde : **aucune requête au modèle** (les modèles Claude de l'API Messages prennent outils, images et
  raisonnement) ; `GET /v1/models` (paginé) fixe la fenêtre (`max_input_tokens`) et corrige `images`
  (`capabilities.image_input.supported`) et `thinking` (`capabilities.thinking.supported`) ; un catalogue
  illisible laisse la fenêtre inconnue.

## 13. `ProviderRegistry` (A1, A32)

Unique, dans nexus. Le backend n'a qu'un résolveur (quel provider/modèle pour quelle demande).

```rust
pub struct ProviderInstanceConfig {
    pub id: String, pub kind: ProviderKind, pub endpoint: Option<String>,
    pub credential: CredentialRef, pub preset: Option<String>, pub quirks: Option<EndpointQuirks>,
    pub default_model: Option<String>, pub model_aliases: BTreeMap<String, String>,
    pub context_window: Option<u64>, pub cost_source: CostBasis, pub prices: BTreeMap<String, ModelPrice>,
    pub command: Option<Vec<String>>, pub env_inherit: Vec<String>, pub extensions: BTreeMap<String, Value>,
}
impl ProviderRegistry {
    pub fn new(resolver: Arc<dyn CredentialResolver>) -> Self;
    pub fn activate_security_gate(&self, proof: SecurityGate);        // A32
    pub fn upsert(&self, config: ProviderInstanceConfig) -> Result<(), ProviderError>; // rechargement à chaud
    pub fn remove(&self, id: &str) -> bool;
    pub fn get(&self, id: &str) -> Result<Arc<dyn AgentProvider>, ProviderError>;
    pub fn list(&self) -> Vec<ProviderInstanceConfig>;
    pub fn resolve_alias(&self, id: &str, alias: &str) -> Result<String, ProviderError>; // inconnu → invalid_request
}
```

Porte (A32) : `upsert` / `get` d'une instance dont `kind != claude_code` (et `!= scripted` en test)
rend `Unsupported { capability: "security_gate" }` tant que `activate_security_gate` n'a pas été
appelé. Aucun secret dans `Debug` ni dans la sérialisation d'une config. `claude-code` est une
instance intégrée, toujours présente.

Écarts et précisions constatés à l'implémentation (`claude-code-sdk-rs/src/agent/registry.rs`) :

- `ProviderInstanceConfig` est `#[non_exhaustive]` (constructeurs `new`, `claude_code`, `native`, `with_*`),
  désérialisé avec champs inconnus refusés (une clé collée sous `api_key` échoue au lieu d'être jetée) ;
  `from_json` renvoie `invalid_request` à message fixe (mauvaise référence d'identifiant, kind inconnu).
- `SecurityGate` ne se construit que par `SecurityGate::attest(&'static str /* lot */)`. `attest` est une
  **simple déclaration de l'hôte** : rien dans nexus ne vérifie que le lot de sécurité du backend existe ni
  qu'il est actif ; la sûreté repose sur l'hôte. L'activation est
  irréversible. La porte garde aussi `test_connection` ; `list()` n'est jamais gardée.
- `remove(id)` rend `false` pour `claude-code` (refus) et pour un id inconnu. `claude-code` peut être
  reconfigurée (même kind), pas remplacée par un autre kind.
- Ajouts : `register_kind_factory(kind, factory)` (point d'extension des kinds codex/acp, ou rejeu en test),
  `test_connection(&config) -> ProviderHealth` (A30 : construit une instance éphémère, `health()`, puis sonde
  d'outil du modèle par défaut pour un native ; n'enregistre rien), `refresh_capabilities(id, model)`,
  `capabilities_for(id, model)`, `config(id)`, `set_transcript_store` (feature `provider-native`).
- `price_table()` rend un `PriceBook` (une `PriceTable` par instance) : le coût d'un modèle est celui des prix de
  SON instance. Chaque `PriceTable` reste la seule à calculer un coût.
- `resolve_alias` : alias connu → cible ; sinon le nom passe tel quel s'il est connu de la configuration (cible
  d'alias, `default_model`, modèle tarifé) ou si l'instance ne déclare aucun alias ; sinon `invalid_request`.
  Le catalogue (asynchrone) n'est pas consulté.
- `quirks` = préréglage ∪ surcharge : booléens en OU, `explicit_parallel_tool_calls` et `reasoning_field` pris
  de la surcharge quand elle les fixe. Une surcharge ne retire pas un drapeau du préréglage.
- Clés d'`extensions` lues : `allow_private_network` (bool), `cli_path` (chaîne), `compaction_keep_recent`
  (entier), `compaction_keep_tool_rounds` (entier), `compaction_stub_ratio` (nombre, 0 à 1),
  `compaction_stub_block` (entier), `codex_home` (chaîne), `env` (objet de chaînes, acp), `thinking` (bool, acp), `login_hint` (chaîne, acp),
  `model_protocol` (`openai_chat` par défaut ou `anthropic_messages`, native), `anthropic_auth` (`bearer` ou
  `api_key`), `anthropic_thinking` (objet avec `type`), `anthropic_prompt_cache` (bool) ; une clé dont le nom évoque un identifiant est refusée.
  Une instance `native` en `anthropic_messages` n'exige pas d'endpoint (sans : l'API d'Anthropic, clé en
  `x-api-key` ; avec : une passerelle, `Bearer` sauf `anthropic_auth: api_key`) et refuse `preset`/`quirks`.
- Kinds : `claude_code`, `native`, `codex` et `acp` construits ; `scripted` sans constructeur répond
  `Unsupported { provider_scripted }` ; sans la feature `provider-native`, `native` répond
  `Unsupported { provider_native }`, sans `provider-codex`, `codex` répond `Unsupported { provider_codex }`, sans `provider-acp`, `acp` répond `Unsupported { provider_acp }`.
  Une instance `codex` se décrit par `command` (le programme seul : des arguments en plus sont refusés,
  `invalid_request`, ils sont ceux de l'adaptateur), `credential` (résolu à chaque `open`, posé dans
  `CODEX_API_KEY` du seul processus), `cost_source` (`unknown`, `free`, `priced` ; `reported` est lu comme
  `unknown`), `prices`, `context_window`, `default_model`, `env_inherit` et l'extension `codex_home`. La porte
  A32 garde `codex` comme `native` : `upsert` répond `Unsupported { security_gate }` tant que le lot sécurité
  n'est pas actif.
  Une instance `acp` se décrit par `command` (programme + arguments, sans secret : un argument qui ressemble à un secret
  est refusé), `cost_source` (`unknown`, `free`, `priced`), `prices`, `context_window`, `default_model`, `env_inherit` et
  les extensions `env` (objet de variables non secrètes ; un nom évoquant un identifiant est refusé), `thinking` (bool),
  `login_hint` (chaîne) ; la porte A32 la garde comme `codex`.

### 13.1 Harnais et fournisseur de modèle (N16, décision `130fa134`)

Un **harnais** exécute la session (Claude Code, Codex, un agent ACP, la boucle native) ; un
**fournisseur de modèle** sert le modèle (Anthropic, OpenAI, DeepSeek, Ollama, vLLM…). Avant N16 les
deux étaient fusionnés dans une instance. Ils se rencontrent par un **protocole** : le format de fil
qu'un harnais parle à son modèle.

| Harnais | Protocole consommé (`ProviderKind::model_protocols`) | Lien appliqué par `open_session` |
|---|---|---|
| `claude_code` | `anthropic_messages` | oui : `ANTHROPIC_BASE_URL` et la clé en variables explicites, l'autre variable d'authentification posée **vide** (§13.2) |
| `native` | `openai_chat` (défaut), `anthropic_messages` (CTX5, §12.1) | oui : provider composé sur l'endpoint du fournisseur de modèle, dans SON protocole ; identifiant résolu **pour le fournisseur de modèle** |
| `codex` | `openai_responses` | non : `Unsupported { model_binding }` — la configuration de fournisseur personnalisé de Codex n'est pas vérifiée contre un vrai `app-server` |
| `acp`, `scripted` | l'agent choisit son modèle | refusé : `ModelProtocolMismatch` avec `accepts` vide |

- `SessionSpec.model_binding: Option<ModelBinding { provider, model }>` ; absent, `open_session` est
  `get(harnais).open(spec)` **inchangé**. Un provider qui reçoit un lien directement (hors registre)
  le refuse (`Unsupported { model_binding }`) plutôt que de l'ignorer.
- `ProviderRegistry::{upsert_model_provider, remove_model_provider, model_provider,
  list_model_providers, open_session}`. `anthropic` est intégré (API du fournisseur, première
  partie) : il ne s'enlève pas et ne se redéfinit pas.
- **Paire vérifiée avant tout lancement** : un protocole que le harnais ne consomme pas est
  `ProviderError::ModelProtocolMismatch { harness, provider, protocol, accepts }` (HTTP 422, `kind`
  `model_protocol_mismatch`), qui nomme les deux côtés.
- **Modèle d'une session** : `spec.model` d'abord, puis `binding.model`, puis le défaut du
  fournisseur de modèle (alias résolus).
- **Identifiants et consentement suivent le fournisseur de modèle** : le `CredentialResolver` est
  appelé avec l'id du fournisseur de modèle, jamais celui du harnais (grant `Provider(<id du
  fournisseur de modèle>)`, A26). Le consentement par origine (A28) suit l'URL du fournisseur de
  modèle : c'est au backend de le lier à cet id.
- **Porte (A32)** : un fournisseur de modèle tiers est refusé tant que la porte de sécurité est
  fermée (`Unsupported { security_gate }`) ; `anthropic` n'en a pas besoin.
- **Lecture sans migration** : `ProviderInstanceConfig::model_provider()` lit le côté modèle d'une
  instance existante (mêmes champs, vus comme un couple) ; `None` pour `acp` et `scripted`.
- Un fournisseur de modèle ne porte aucun secret : `credential` est une référence, et un champ
  inconnu (un `api_key` collé) est refusé.

### 13.2 Mesure sur le vrai CLI Claude Code (2026-10-05, version 2.1.287)

Pourquoi l'autre variable d'authentification est posée vide. `claude -p` lancé contre un serveur
HTTP local qui capture les en-têtes (les valeurs ne sont comparées qu'à celles du test, jamais
affichées) :

| Cas | Variables | En-têtes reçus |
|---|---|---|
| A | `ANTHROPIC_BASE_URL` + `ANTHROPIC_AUTH_TOKEN` | `Authorization: Bearer <jeton>` seul |
| B | `ANTHROPIC_BASE_URL` + `ANTHROPIC_API_KEY` | `x-api-key` seul |
| C | jeton **et** une clé d'hôte présente | **les deux** : la clé de l'hôte part vers l'URL de base |
| D | jeton et `ANTHROPIC_API_KEY=""` | `Authorization` seul : la valeur vide supprime l'en-tête |

Le cas C est le risque : un Claude Code lié à une passerelle tierce enverrait la clé Anthropic de
l'hôte à cette passerelle, parce que la politique d'environnement de Claude Code hérite les
variables `ANTHROPIC_*`. Le cas D est le remède, appliqué par `open_session`. Rejouable :
`cargo test --test real_claude_gateway -- --ignored` (nécessite `claude` installé ; aucune requête ne
quitte la machine, l'URL de base est locale). **Non prouvé** : aucune passerelle réelle, aucun
Bedrock ni Vertex.

### 13.3 Outils livrés avec nexus (N24)

Une instance native qui le demande a des outils sans que la session ait à les configurer :
`extensions.nexus_tools` = `true` (cherche `nexus-tools` à côté du programme puis dans le `PATH`) ou
`{"program": "...", "args": [...], "env": {...}}`. Le harnais lance alors `nexus-tools` comme **son enfant**
(MCP sur stdio, `--trust-harness` : le harnais est l'unique client et applique la politique avant tout appel, il
n'y a pas de profil signé à fabriquer) sous le nom de serveur `nexus`, avec pour périmètre le répertoire de la
session et ses `extra_dirs`. Une session qui nomme déjà son propre serveur `nexus` garde le sien. L'attache n'a
lieu que pour un modèle capable d'appeler des outils ; sinon `provider_notice { default_tools_skipped }` et la
session reste un simple échange de texte.

**Noms canoniques.** Les outils de ce serveur (`Read`, `Write`, `Edit`, `NotebookEdit`, `Glob`, `Grep`, `Bash`,
`Monitor`, `TaskStop`, `WebFetch`, `WebSearch`) portent, en plus de `mcp__nexus__<outil>`, le nom que Claude Code
leur donne. Un motif écrit `Read(.env*)` ou `Bash(git *)` s'applique ; l'exposition suit aussi (`allow: ["Read"]`
n'offre que `Read`, `deny: ["Bash"]` retire `Bash`). Un outil d'un AUTRE serveur qui s'appellerait `Read` n'hérite
de rien : le nom canonique n'est donné qu'au serveur `nexus`. `tool_call` et `permission_ask` portent le nom
canonique et la vraie catégorie (lecture, édition, recherche, commande, web).

**Ce à quoi un motif est comparé** (`providers/native/policy_args.rs`) : jamais le JSON entier.
- *Commande* (`Bash`, `Monitor`) : la ligne est coupée en commandes simples (`;`, `&`, `|`, retour à la ligne,
  hors guillemets, sous-shells et groupes aussi). Un `deny` qui reconnaît la ligne ou **une** partie refuse ; un
  `allow` exige **chaque** partie permise. Une substitution (`$(…)`, accents graves, `<(…)`, guillemet non
  fermé) n'est jamais autorisée par un motif à argument (elle tombe sur le mode) et les commandes qu'elle contient
  sont soumises aux `deny`. `Bash(git *)` ne couvre donc pas `git status && rm -rf ~`.
- *Chemin* (`Read`, `Write`, `Edit`, `NotebookEdit`) : sous sa forme normale (relatif au répertoire de la
  session, `.` et `..` résolus). Un `deny` essaie aussi le chemin tel qu'écrit et son dernier composant (un motif
  sans `/` vaut « n'importe où ») ; un `allow` n'a que la forme normale. `./.env`, `src/../.env` et le chemin
  absolu sont refusés par `Read(.env*)`, et `src/../.env` n'est pas couvert par `Edit(src/*)`.
- *Web* : `domain:<hôte>` pour `WebFetch` ; la requête pour `WebSearch`. Les deux **demandent** par défaut
  (catégorie web) ; `auto_edits` laisse passer les éditions, pas les commandes ni le web.
- Un champ absent ou illisible n'est jamais autorisé par un motif à argument ; un `deny` à argument le reconnaît
  (échec fermé, A35).

Limites dites : la comparaison est lexicale (un lien symbolique innocent vers `.env` est jugé sur son nom ; ce qui
borne les outils de fichiers est le périmètre de `nexus-tools`, qui résout les liens) ; un shell lit tout ce que son
utilisateur système lit : la politique décide de ce qui est *demandé*, ce n'est pas un bac à sable (capacité
`sandbox: none`, information et non barrière : `trust` s'ouvre).

**Fermeture.** `close` d'une session native ferme l'entrée du serveur et lui laisse 2,5 s pour partir avant de le
tuer : `nexus-tools` arrête alors les commandes de la session et leurs descendants. Un `SIGKILL` du serveur ne
leur laisse pas cette chance (limite).

**Un serveur par session, borné au lancement (N27).** Le harnais ne partage jamais un `nexus-tools` entre
sessions : chaque session native a **son** processus, et ce processus est borné par construction, en défense en
profondeur derrière la politique du harnais.
- *stdio seulement* : `--trust-harness` vaut pour un client unique sur un tube privé ; combiné à `--listen`
  (HTTP), le programme refuse de démarrer (code 2, « --trust-harness is for one harness over a private pipe; it
  cannot be combined with --listen »).
- *portée fixée au lancement* : `--cwd` et `--add-dir` (le répertoire de la session et ses `extra_dirs`) sont tout
  le périmètre des outils de fichiers de ce processus ; deux sessions de répertoires différents ne lisent pas les
  fichiers l'une de l'autre (ce que borne `Read`/`Write`/`Edit`, pas ce qu'un shell lit).
- *`--tools`* : `--tools Read,Grep,…` (noms canoniques, casse comprise) est la liste des seuls outils du
  processus : `tools/list` n'en montre pas d'autre et un `tools/call` d'un autre outil est refusé (`unknown tool`,
  erreur MCP `-32602`) même demandé directement. Un nom inconnu est une erreur de démarrage (code 2) qui liste les
  noms valides ; un nom canonique que la plate-forme n'a pas (`Bash` sous Windows) est accepté et simplement absent.
  Répété, chaque `--tools` restreint le précédent ; avec un profil signé ou `--unrestricted`, c'est une
  intersection, jamais plus large que le profil. Le harnais passe l'ensemble que la politique de la session
  **peut exposer** (`nexus_tools_bound` : règle d'exposition appliquée aux onze outils, avec le mode le plus haut
  que la session peut atteindre par `set_policy_mode` sous son plafond — `plan_only` ne borne le processus aux
  lectures que si le plafond est `plan_only`) ; un `--tools` dans `extensions.nexus_tools.args` restreint encore.
- *jetons signés réservés au HTTP* (et au stdio d'un client qui n'est pas le harnais : `NEXUS_TOOLS_PROFILE`) :
  `--listen` vérifie un jeton à chaque requête, `--trust-harness` n'en demande aucun.

Coût mesuré d'un processus par session (binaire `release`, macOS, M4 Max chargé) : environ 4,2 Mo de RSS au repos
après `initialize` ; démarrage jusqu'à la réponse `initialize` en moyenne 7 à 40 ms sur 20 lancements (médiane
3 à 10 ms). Le **premier** lancement du binaire depuis un processus neuf paie environ 300 ms côté système (même
`--version`, qui ne démarre rien). Rejouable : `cargo test -p nexus-tools --release --test session_bound --
--ignored --nocapture`.

**`WebSearch`** n'existe que si le serveur a au moins un moteur configuré (`args: ["--search-engine", …]`).

**Navigateur optionnel (N23).** `extensions.browser` = `true` (cherche `obscura` dans le `PATH`) ou
`{"program": "...", "args": [...]}` : Obscura est **attaché** comme serveur MCP externe `browser` (`obscura mcp`),
jamais compilé chez nous (V8 en C++, hors règle « Rust seul » ; V8 hors de notre processus). Configurer
l'instance vaut autorisation. Exécutable absent : aucun outil `browser_*`, `provider_notice { browser_unavailable }`,
et un appel direct est refusé (`unknown tool`). Jamais `--stealth` ni `--allow-private-network` (refusés à la
configuration), `OBSCURA_ALLOW_PRIVATE_NETWORK=0` posé et non modifiable. Les outils, relevés dans la documentation
d'Obscura (non annotés par le serveur), sont classés par leur nom : lecture (`browser_snapshot`, `_markdown`,
`_links`, `_extract`, `_get_cookies`…) en lecture seule, sans approbation et offerts en `plan_only` ; navigation
(`browser_navigate`, `_back`, `_tab_new`…) en catégorie web, qui demande ; tout le reste (clic, saisie,
`browser_evaluate`, écriture de cookies) demande, et un `browser_*` inconnu est traité en interaction. Une
destination de `browser_navigate`/`browser_tab_new` est jugée **avant** toute demande : schéma autre que http(s),
nom local (`localhost`, `.local`, `.internal`, sans point), adresse IP littérale hors des plages publiques
(boucle locale comprise). La protection SSRF d'Obscura reste la seconde ligne. Non établi : la liste d'outils vient de
la documentation, aucun Obscura n'est installé ici ; le test réel (`#[ignore]`, `NEXUS_REAL_OBSCURA`) n'a pas été joué.

## 14. Table `Message` (SDK) → `AgentEvent` → `ChatEvent` (backend)

Relevée le 2026-10-05 sur `claude-code-sdk-rs/src/types.rs` (`Message`, `ContentBlock`,
`StreamEventData`) et sur le backend (`src/chat/types.rs` : 32 variantes de `ChatEvent` ;
`ChatManager::message_to_events`, `parse_permission_control_msg`, `oob_listener::extract_payload`).
La projection `Message → AgentEvent` est la fonction publique
`providers::claude_code::map_message(&Message, &mut MapState) -> Vec<AgentEvent>` ; la projection
`AgentEvent → ChatEvent` est `agent_event_to_chat_event` côté backend.

### 14.1 Événements issus du flux du provider

| Source SDK | `AgentEvent` | Champ `AgentEvent` ← clé SDK | `ChatEvent` | Champ `ChatEvent` ← champ `AgentEvent` |
|---|---|---|---|---|
| `Assistant` → `ContentBlock::Text` | `text` | `text` ← `text` ; `parent` ← `parent_tool_use_id` | `assistant_text` | `content` ← `text` ; `parent_tool_use_id` ← `parent` |
| `Assistant` → `ContentBlock::Thinking` | `thinking` | `text` ← `thinking` ; `signature` ← `signature` (vide → `None`) | `thinking` | `content` ← `text` (signature non transmise) ; `parent_tool_use_id` ← `parent` |
| `Assistant` → `ContentBlock::ToolUse` | `tool_call` (`input_complete: true`) | `id` ← `id` ; `name` ← `name` ; `input` ← `input` ; `category`, `canonical` calculés | `tool_use`, ou `tool_use_input_resolved` si l'`id` a déjà été vu avec `input_complete: false` | `id` ; `tool` ← `name` ; `input` ; `parent_tool_use_id` ← `parent` |
| `StreamEvent` → `ContentBlockStart` avec `content_block.type == "tool_use"` | `tool_call` (`input_complete: false`) | `id` ← `content_block.id` (défaut `""`) ; `name` ← `.name` (défaut `""`) ; `input` ← `.input` (défaut `{}`) | `tool_use` | idem |
| `Assistant` ou `User.content_blocks` → `ContentBlock::ToolResult` | `tool_result` | `id` ← `tool_use_id` ; `output` ← `content` (`Text` → chaîne, `Structured` → tableau, absent → `None`) ; `is_error` ← `is_error.unwrap_or(false)` | `tool_result` | `id` ; `result` ← `output` (chaîne, tableau, ou `null` si absent) ; `is_error` ; `parent_tool_use_id` |
| `User` sans `content_blocks` (texte) | `user_echo` | `text` ← `content` | en tour : rien (comme aujourd'hui) ; hors tour : `background_output { source: "user" }` | — |
| `StreamEvent` → `ContentBlockDelta` → `TextDelta` | `delta { kind: text }` | `text` ← `text` ; `index` ← `index` | `stream_delta` | `text` ; `parent_tool_use_id` ← `parent` |
| `StreamEvent` → `ContentBlockDelta` → `ThinkingDelta` | `delta { kind: thinking }` | `text` ← `thinking` | (aucun aujourd'hui) | — |
| `StreamEvent` → `ContentBlockDelta` → `InputJsonDelta` | `delta { kind: tool_input }` | `text` ← `partial_json` ; `tool_call_id` ← id du bloc d'index égal | (aucun aujourd'hui) | — |
| `StreamEvent` → `MessageStart`, `MessageDelta`, `ContentBlockStop`, `MessageStop`, `ContentBlockStart` non `tool_use` | (rien) | — | — | — |
| `System { subtype: "init" }` | `session_started` | `provider_session_id` ← `data.session_id` ; `model` ← `data.model` ; `tools` ← `data.tools[]` (chaînes) ; `mcp_servers` ← `data.mcp_servers[]` (`name`, `status`) ; `native_mode` ← `data.permissionMode` ; `policy_mode` ← table §6 ; `cwd` ← `data.cwd` | `system_init` | `cli_session_id` ← `provider_session_id` (défaut `""`) ; `model` ; `tools` ; `mcp_servers` ← `[{name, status}]` ; `permission_mode` ← `native_mode` ; nouveaux (A42) : `provider`, `capabilities`, `tool_policy` ajoutés par le backend |
| `System { subtype: "compact_boundary" }` | `compaction { phase: completed }` | `trigger` ← `data.compact_metadata.trigger` (`"manual"`/`"auto"`, absent → `auto`) ; `pre_tokens` ← `data.compact_metadata.pre_tokens` | `compact_boundary` | `trigger` (chaîne) ; `pre_tokens` |
| hook `PreCompact` (callback en protocole, pas un `Message`) | `compaction { phase: started }` | `trigger` ← `HookInput::PreCompact.trigger` ; réponse au CLI : `{"systemMessage": <texte de before_compaction>}` si ce texte n'est pas vide, sinon `{}` (le CLI ajoute `systemMessage` aux instructions du résumé, ignore `reason` et rejette `hookSpecificOutput` : mesuré sur Claude Code 2.1.295, M2c) ; v8 : `compaction_directive` est demandé aussi, et un modèle nommé donne `provider_notice { compaction_model_ignored }` (le CLI n'a aucun moyen de choisir le modèle du résumé, mesuré sur 2.1.296), la réponse au CLI ne change pas | `compaction_started` | `trigger` |
| `System { subtype: task_started \| task_progress \| task_updated \| task_notification }` | `task_update` | `phase` ← suffixe du sous-type ; `task_id` ← `data.task_id` ; `tool_call_id` ← `data.tool_use_id` ; `description`, `status`, `summary` ← clés homonymes ; `event_id` ← `data.uuid` ; `data` ← `data` entier | `workflow` | `subtype` ← `"task_" + phase` ; `data` ← `data` (dédoublonnage sur `event_id`) |
| `System { subtype: "background_tasks_changed" }` | `background_tasks` | `tasks[]` ← `data.tasks[]` (lecture tolérante : `id`\|`task_id`, `type`\|`kind`, `description`\|`command`, `status`) | (compteur `cli_background_tasks` ← `tasks.len()` ; `active_tasks_update` quand B13b remplace le suivi par PID) | — |
| `System { subtype: "notification", key: "stop-hook-block-cap" }` | `provider_notice { kind: "stop_hook_block_cap" }` | `data` ← `{ provider: "claude_code", cap: 9, text }` (le CLI a passé outre le 9ᵉ blocage d'affilée d'un hook `Stop` / `SubagentStop`, mesuré 2.1.296) | comme ci-dessous | — |
| `System` d'un autre sous-type (`status`, inconnu) | `provider_notice` | `kind` ← `subtype` ; `data` ← `data` | en tour : rien ; hors tour : `background_output { source: "system:" + kind, content: pretty(data) }` | vidage opaque, aucun champ lu (seule exception admise à A5 : c'est déjà un vidage JSON aujourd'hui) |
| `Result` | `done` | `subtype` ← `subtype` ; `stop_reason` ← table ci-dessous ; `is_error` ; `result_text` ← `result` ; `duration_ms` ; `duration_api_ms` ; `num_turns` ; `provider_session_id` ← `session_id` ; `cost` ← `{ usd: total_cost_usd, basis: reported }` (ou `subscription`/`unknown` selon l'instance) ; `usage` ← `usage` (`input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`) et `by_model` ← `modelUsage` ; `structured_output` | `result` | `session_id` ← `provider_session_id` ; `duration_ms` ; `cost_usd` ← `cost.usd` ; `subtype` ← `subtype` (défaut d'après `stop_reason`) ; `is_error` ; `num_turns` ; `result_text` ; nouveau : `cost_basis` (A21) |
| contrôle `can_use_tool` (canal de contrôle, pas un `Message`), outil ≠ `AskUserQuestion` | `permission_ask` | `request_id` ← `request_id`\|`requestId` (racine) ; `tool_name` ← `request.tool_name`\|`toolName` (défaut `"unknown"`) ; `input` ← `request.input` (défaut `{}`) ; `tool_call_id` ← `request.tool_use_id`\|`toolUseId` ; `parent` ← dernier `parent_tool_use_id` vu sur le flux ; `scopes` ← `[once]` si `permission_suggestions` absent ou vide, sinon `[once, session, always]` | `permission_request` | `id` ← `request_id` ; `tool` ← `tool_name` ; `input` ; `parent_tool_use_id` ← `parent` |
| contrôle `can_use_tool` avec `tool_name == "AskUserQuestion"` | `question { reply: turn }` — l'adaptateur clôt la requête par un `deny` portant `QUESTION_POSED_MESSAGE` (§15.6) : le tour s'arrête, la réponse arrive comme tour suivant. Un `allow` sans réponse serait lu par le CLI comme « l'utilisateur n'a pas répondu » | `question_id` ← `request_id` ; `tool_call_id` ← `tool_use_id` ; `questions` ← `input.questions` (lecture tolérante) ; `input` ← `input` | `ask_user_question` | `id` ← `question_id` ; `tool_call_id` (défaut `""`) ; `questions` ← `input.questions` (brut, défaut `[]`) ; `input` ; `parent_tool_use_id` |
| contrôle `hook_callback` | (aucun événement : traité par l'adaptateur, appelle `SessionHooks`) ; v7 : `UserPromptSubmit` → `user_prompt_submit` (réponse `{decision:"block", reason}` et notice `prompt_blocked`, ou `hookSpecificOutput.additionalContext`), `Stop` → `before_stop` et `SubagentStop` → `before_subagent_stop` (réponse `{decision:"block", reason}`), `Notification` → `notification` (réponse `{}` ; le type `permission_prompt` n'est pas retransmis : la façade le dit elle-même à chaque `can_use_tool`, que le CLI n'envoie pas en notification aux callbacks SDK), `systemMessage` ← `HookReply::system_message` et notice `hook_system_message`. `SessionStart` n'arrive JAMAIS à un callback SDK (mesuré) : la façade appelle `session_start` elle-même avant le premier tour et ouvre le premier message envoyé au CLI par son contexte | — | — | — |
| fin du flux SDK sans `Result` (processus mort) | `error { process_exited }` | `code` si connu | `session_error` | `reason: "subprocess_exited"`, message fixe |
| erreur d'item du flux SDK | `error { … }` (classée, §7) | — | `error` (ou `retrying` si `retryable()` et aucun octet émis) | `message` ← `"Error: " + Display` |

`subtype` → `stop_reason` : `success` → `completed` ; `error_max_turns` → `max_turns` ;
`error_during_execution` → `completed` quand le tour se termine sur une QUESTION POSÉE (§15.6 :
c'est l'interruption de l'adaptateur qui l'a fini, pas un arrêt de la personne — le harnais natif
finit ce tour-là `completed`, A45 ; mesuré le 24/11/2026 sur l'orchestrateur, session 76faba47,
événements 39613-39618 : rapporté `interrupted`, l'hôte fermait la question qu'il venait de recevoir
8 ms après son apparition), `interrupted` si une interruption a été demandée pendant le tour,
sinon `error` ; `error_max_budget_usd` → `budget_exceeded` ; autre → `error` si `is_error`, sinon
`completed`.
La question posée est le seul cas qui PRIME sur `is_error` : le drapeau n'est levé qu'au moment où
l'adaptateur clôt une question puis interrompt aussitôt, et l'ouverture du tour suivant le remet à
faux, donc le `result` qui suit est celui de cette interruption. Une vraie panne d'API n'est pas
perdue pour autant : `done.error` reste classé à partir du texte du résultat, même sur un tour
`completed` qui porte `is_error`. Partout ailleurs, `is_error` garde son `error`, sauf
`error_max_turns` (→ `max_turns`) et `error_max_budget_usd` (→ `budget_exceeded`).

`question.reply` : `turn` = la réponse de l'utilisateur part comme un tour ordinaire
(`send_turn`), l'outil ayant déjà été débloqué par l'adaptateur (Claude Code : comportement actuel
de `InputResponse`) ; `call` = répondre par `answer_question`. `answer_question` sur une question
`reply: turn` → `Unsupported { capability: "answer_question" }`.

Hors tour, le backend reconstruit `background_output` à partir des événements de `out_of_band()`
regroupés par `seq` : `source` = `"assistant"` (groupe venant d'un message assistant),
`"tool_result"` (groupe contenant un `tool_result` venu d'un message utilisateur), `"user"`
(`user_echo`), `"system:<kind>"` (`provider_notice`) ; `content` = lignes jointes par `\n` (`text`
brut, `[thinking] …`, `[tool_use: <name>]`, `[tool_result] …`) ; `correlation_id` ← `parent`.
Règle de provenance, sans état caché : un groupe `seq` qui ne contient que des `tool_result` vient
d'un message utilisateur.

### 14.2 `ChatEvent` synthétisés par le backend (sans source dans le provider)

Inchangés par le contrat, toujours produits par le backend : `user_message`, `system_hint`,
`tool_use_input_resolved` (2ᵉ `tool_call` du même `id`), `tool_cancelled` (appels sans résultat à
l'interruption), `streaming_status`, `pending_queue`, `permission_decision` (après
`answer_permission`), `permission_mode_changed` (après `set_policy_mode` ; ou depuis
`policy_mode_changed` quand le provider change de mode seul), `model_changed` (après `set_model` ;
ou depuis `model_changed`, que le provider émet lui-même quand une directive `before_turn` change le
modèle du tour — v4), `compaction_recovery`, `auto_continue`,
`auto_continue_state_changed`, `retrying`, `tools_cancelled` (après `cancel_tools` :
`cli_pid` ← `diagnostic.pid`, `killed_count` ← `tools_cancelled`), `active_tasks_update`,
`secret_request`, `secret_request_resolved`, `session_closed` (A45, émis par `close_session`).

Bilan : les 32 variantes ont une source nommée. 12 viennent d'un `AgentEvent` (`assistant_text`,
`thinking`, `tool_use`, `tool_result`, `stream_delta`, `result`, `system_init`,
`compact_boundary`, `compaction_started`, `workflow`, `permission_request`, `ask_user_question`),
3 d'un `AgentEvent` d'erreur ou hors tour (`error`, `session_error`, `background_output`), 17 du
backend seul.

## 15. JSON de contrôle Claude Code (`providers/claude_code/control.rs`)

Tout le JSON de contrôle écrit vers le CLI vit dans ce seul module. Les formes ci-dessous sont
celles que le backend écrit à la main aujourd'hui ; la conformité les compare **octet pour octet**
(hors `request_id` aléatoire) à ce que `fake_claude` reçoit sur stdin. L'ordre des clés est celui
de `serde_json` sans `preserve_order` (alphabétique).

| # | Fonction | JSON |
|---|---|---|
| 15.1 | `permission_allow(request_id, updated_input)` | `{"response":{"request_id":R,"response":{"behavior":"allow","updatedInput":I},"subtype":"success"},"type":"control_response"}` — `I` = `updated_input` ou l'entrée d'origine conservée par l'adaptateur (`{}` si inconnue) |
| 15.2 | `permission_deny(request_id, message)` | `{"response":{"request_id":R,"response":{"behavior":"deny","message":"User denied the permission request"},"subtype":"success"},"type":"control_response"}` (message par défaut ; remplacé si `deny.message` est fourni) |
| 15.3 | `set_permission_mode(mode)` | `{"request":{"mode":M,"subtype":"set_permission_mode"},"request_id":U,"type":"control_request"}` |
| 15.4 | `set_model(model)` | `{"request":{"model":M,"subtype":"set_model"},"request_id":U,"type":"control_request"}` |
| 15.5 | `interrupt()` | `{"request":{"subtype":"interrupt"},"request_id":U,"type":"control_request"}` (forme de `InteractiveClient::build_interrupt_json`, réutilisée telle quelle ; le `subtype` est celui que le CLI 2.1.3xx attend — la forme sans lui, écrite ici jusqu au 24/11/2026, ne venait d aucune mesure) |
| 15.6 | clôture `AskUserQuestion` | forme 15.2 (`deny`) avec `message` = `QUESTION_POSED_MESSAGE`, puis `interrupt` (15.5, `turn_only`) qui termine le tour. Un `allow` sans `answers` donne « The user did not answer the questions » et le modèle abandonne ; le refus seul laisse le CLI rappeler le modèle, qui continue un moment (ce que l'utilisateur observe) : d'où l'interruption. Cette interruption est CELLE DE L'ADAPTATEUR : le `result` qu'elle provoque (`error_during_execution`, `is_error: false`) est rapporté `completed` (voir la table `subtype` → `stop_reason`), jamais `interrupted` — un hôte qui lit `interrupted` comme « quelqu'un a arrêté le tour » ferme la question qu'il vient de recevoir |
| 15.7 | réponse de hook | `build_hook_response_json(request_id, result)` (existant, déplacé sans changement) |
| 15.8 | `apply_effort(level)` (v13) | `{"request":{"settings":{"effortLevel":L},"subtype":"apply_flag_settings"},"request_id":U,"type":"control_request"}` — `L` = niveau, ou `null` pour le défaut du modèle |
| 15.9 | `get_settings()` (v13) | `{"request":{"subtype":"get_settings"},"request_id":U,"type":"control_request"}` ; le niveau en vigueur est à `response.response.applied.effort` |

Non reproduit : la forme du relais NATS `{"type":"control_response","response":{"allow":<bool>}}`
(sans `request_id` ni `behavior`). Le relais devient un appel à `answer_permission` sur
l'instance propriétaire, donc la forme 15.1/15.2 (tâche backend B12b).

Portée d'une autorisation : `scope: once` → 15.1 seul ; `session` / `always` → 15.1 avec
`"updatedPermissions"` reprenant les suggestions du CLI (`request.permission_suggestions`) pour la
destination `session` / `localSettings`. Le backend n'envoie que `once` aujourd'hui.

**Règle de non-rétrogradation** : si `scope` vaut `session` ou `always` mais que le CLI n'a fourni
aucune suggestion utilisable (`permission_suggestions` absent, null ou tableau vide), la façade
**ne répond pas** `behavior: allow` sans `updatedPermissions` — ce serait une rétrogradation
silencieuse de portée. Elle réinsère la demande en attente et renvoie
`ProviderError::Unsupported { capability: "permission_scope" }`. L'appelant peut alors
réessayer avec `scope: once`. La façade n'annonce `session`/`always` dans `PermissionAsk.scopes`
que lorsque la demande dispose de suggestions, de façon à ce que l'hôte ne propose jamais des
portées qu'elle sait ne pas pouvoir honorer.

`SessionSpec` → `ClaudeCodeOptions` (identique à `ChatManager::build_options`) : `model`, `cwd`,
`system_prompt` (`replace` → `--system-prompt`, `append` → `--append-system-prompt`),
`permission_mode` ← §6, `max_turns`, `include_partial_messages` ← `deltas`,
`permission_prompt_tool_name` ← `"stdio"`, `cli_channel_buffer_size` ← 8192, `mcp_servers`,
`allowed_tools` / `disallowed_tools` ← `policy.allow` / `policy.deny` (omis si vides), `resume` ←
jeton, `add_dirs` ← `extra_dirs`, `env` ← `EnvSpec.set`, `cli_path` ← extension, hooks
`PreToolUse` / `PostToolUse` / `PreCompact` / `UserPromptSubmit` / `Stop` / `SubagentStop` / `Notification` (matcher `None`) ← `SessionHooks` quand présent (`before_compaction` → `systemMessage`, cf. §14.1 ; v7 : pas de `SessionStart`, que le CLI n'envoie pas aux callbacks SDK).

### Santé locale d’instance Claude Code (opt-in)

`ClaudeCodeConfig.health_context: Option<LaunchContext>` fournit les coordonnées
non secrètes PATH/cwd d’une **sonde d’instance locale**, pas celles de toutes les
futures sessions. `None` conserve la sonde historique. `Some` réutilise
`get_cli_version_in` et `LocalCliContext::for_health` : le cwd explicite doit être
absolu et exister comme répertoire au préflight. Un contexte incomplet ou invalide
rend la santé `Unavailable` avec une erreur `Protocol` issue de `ConfigError`
(`health_context_cwd_not_absolute` / `health_context_cwd_not_directory` pour ces
refus), avant tout processus et sans repli de cwd. Un nom de CLI configuré mais
absent reste `CliNotFound` avec ce nom, sans essayer le CLI par défaut.

Ce contexte ne remplace ni `SessionSpec.cwd` ni son PATH ; `build_options` garde
les coordonnées propres à la session. La sonde ne reçoit pas `options.env` en
bloc ni les identifiants MCP, ne télécharge rien et ne connecte aucun compte.
Les branches factory personnalisée et instance distante gardent leur portée et
leur priorité. Le contrôle de répertoire ne canonicalise pas le cwd et ne donne
aucune garantie TOCTOU après sa vérification.

Preuve locale Unix sur la source `5d0e5c26` :
`claude-code-sdk-rs/tests/claude_health_context.rs` (8 tests avec faux CLI, sans compte), plus
`health_context_is_opt_in_and_does_not_replace_session_coordinates` (unitaire).
Le mutant du seul acheminement PATH donne un échec causal nommé puis un succès
après restauration ; celui des deux gardes cwd donne trois échecs causaux nommés
(absent, fichier, relatif) puis les huit tests réussissent après restauration.
Ces preuves ne mesurent ni Windows, ni SSH, ni le raccordement du backend.

## 16. Versionnement et features cargo (A12, A14)

- Historique : v1 (e15cd6e, 81ad207) ; **v2** = v1 + champ optionnel `done.error` (ajout compatible :
  un pair v1 qui l'ignore reste correct) ; **v3** = v2 + variante `ProviderError::ModelProtocolMismatch`
  (kind `model_protocol_mismatch`, N16 ; ajout compatible : un pair v2 qui ne la connaît pas la traite
  comme une erreur inconnue) ; **v4** = v3 + méthode à défaut `SessionHooks::before_turn(&TurnContext) ->
  TurnDirective` et ses deux types (ajout compatible : un hôte v3 n'implémente pas la méthode et rien ne
  change pour lui ; aucune forme sérialisée ne bouge : `tests/snapshots/agent_contract_v4.json` ne diffère
  de v3 que par la version), scénario de conformité `directive_modele` (26 scénarios) ; **v5** = v4 + méthode
  à défaut `ModelEndpoint::probe_images(&str) -> Option<bool>` (ajout compatible : un endpoint v4 rend `None`,
  inconnu) et décision `images` par modèle du natif (§5 ; champs optionnels `EndpointProbe.images`,
  `ChatMessage.images`, `EndpointQuirks.vision_probe` / `vision`, hors formes listées ci-dessous :
  `tests/snapshots/agent_contract_v5.json` ne diffère de v4 que par la version) ; **v6** = v5 + méthode à
  défaut `AgentSession::compact(Option<String>) -> Result<CompactOutcome, ProviderError>`, type
  `CompactOutcome` et champ `Capabilities::compaction_manual` (`#[serde(default)]`, `false` : un pair v5
  qui l'ignore reste correct), scénario `compaction` étendu à ce champ (19 champs). ; **v7** = v6 + cinq méthodes à défaut de `SessionHooks` (`session_start`, `user_prompt_submit`, `before_stop`,
  `before_subagent_stop`, `notification` : les événements de Claude Code, ISO1), le type `HookReply` et les
  types d'entrée `SessionStartInfo` / `PromptInfo` / `StopInfo` / `SubagentStopInfo` / `NotificationInfo`
  (ajout compatible : un hôte v6 n'implémente rien et rien ne change pour lui ; aucune forme sérialisée ne
  bouge : `tests/snapshots/agent_contract_v7.json` ne diffère de v6 que par la version) ; côté SDK,
  variantes `HookInput::SessionStart` / `HookInput::Notification` et champs optionnels
  `last_assistant_message` (`Stop`, `SubagentStop`), `agent_id` / `agent_type` (`SubagentStop`) ; **v8** = v7 +
  méthode à défaut `SessionHooks::compaction_directive(&CompactionInfo) -> CompactionDirective`, le type
  `CompactionDirective { model }` et le champ `Capabilities::compaction_model` (`#[serde(default)]`, `false` :
  un pair v7 qui l'ignore reste correct ; natif oui, Claude Code / Codex / ACP non), scénario `compaction`
  étendu à ce champ (20 champs), notices `compaction_model` / `compaction_model_ignored` (N-C1) ; **v9** = v8 +
  événement `quota` (QUOTA) et `rate_limited.resets_at_ms` ; **v10** = v9 + le type `ReasoningEffort { low,
  medium, high }`, le champ `TurnDirective::reasoning_effort` (`TurnDirective` sérialisable, `#[serde(default)]` :
  un hôte v9 n'écrit rien et rien ne change pour lui), le champ `Capabilities::reasoning_effort`
  (`#[serde(default)]`, `false` : un pair v9 qui l'ignore reste correct ; natif oui quand l'endpoint l'écrit,
  Claude Code / Codex / ACP non), la méthode à défaut `ModelEndpoint::applies_reasoning_effort() -> bool`
  (`false`), le champ `CompletionRequest::reasoning_effort` et le quirk `EndpointQuirks::no_reasoning_effort`
  (préréglage `deepseek`), scénario `directive_modele` étendu à ce champ (21 champs), notice
  `reasoning_effort_ignored` ; l'instantané v10 ne diffère de v9 que par la version et ce champ.
  **v11** = v10 + `Capabilities::images_source` (défaut compatible `unknown`) et
  `ModelInfo::input_modalities` optionnel : Codex conserve `model/list.inputModalities`,
  ACP honore `promptCapabilities.image` de la connexion. Les images du contrat (base64)
  deviennent `image.url` data URI dans Codex, `image{mimeType,data}` dans ACP, dans l'ordre
  des blocs ; même validation conservatrice MIME/base64/5 MiB que l'entrée CLI SDK.
  Les tests fake et schémas prouvent le transport, PAS la vision d'un vrai modèle.
  Un changement de modèle Codex vérifie de nouveau la déclaration avant toute image.
  **v12** = v11 + `Capabilities::hook_points` optionnel : cinq points de cycle de vie
  (`session_start`, `user_prompt_submit`, `before_stop`, `before_subagent_stop`, `notification`).
  Les trois points de boucle restent gouvernés par `hooks` ; en l'absence du nouveau champ,
  tous les points gardent le sens historique de `hooks`. Le golden v12 contient une capacité
  partielle où le champ est présent, en plus des exemples historiques où il est omis : son
  omission dans tous les exemples ne doit pas laisser sa forme interne sans garde de contrat.
  v11 reste conservé, déjà publié et épinglé par le backend ; le lot hooks ne le réécrit pas.
  **v13** = v12 + les niveaux `xhigh` et `max` de `ReasoningEffort`, `ModelInfo::supported_efforts` et
  `ModelInfo::default_effort` (optionnels, omis quand inconnus), la méthode à défaut
  `AgentSession::set_reasoning_effort`, `TurnDirective::omit_reasoning_effort` (optionnel sur le fil)
  et la notice `reasoning_effort_applied`. Scénario de conformité
  `changement_effort` (27 scénarios). Claude Code et Codex déclarent `reasoning_effort`. Le golden v12, publié,
  n'est pas réécrit.
  Le fichier
  `tests/snapshots/agent_contract_v2.json` est conservé : le backend et le frontend, tant qu'ils sont en
  v2, le copient comme fixture.
  L'instantané v2 porte aussi `provider_instance_config` (natif avec préréglage, prix et extension ; ACP ; Claude Code) : une entrée d'instantané ajoutée pour une
  forme que le registre sérialisait déjà, **sans changement de forme ni de `CONTRACT_VERSION`**.
  De même, `images` passe à `true` pour Claude Code (§5, A12 révisée) : une VALEUR de capacité d'un provider change,
  pas une forme ni une signature, **sans changement de `CONTRACT_VERSION`**.
  De même, `background_tasks` passe à `true` pour le natif quand la session a le `Bash` de `nexus-tools` (§5) :
  une VALEUR de capacité, aucune forme sérialisée ne bouge (le `structuredContent` de `nexus-tools` est un
  protocole MCP entre le harnais et son serveur, hors contrat), **sans changement de `CONTRACT_VERSION`**.
- `agent::CONTRACT_VERSION: u32`. Monte de 1 à chaque changement d'une forme sérialisée
  (`AgentEvent`, `Capabilities`, `ProviderError`, `ToolPolicy`, `ResumeToken`) ou d'une signature de
  trait. Les instantanés JSON de `tests/agent_contract_snapshots.rs` portent la version : changer
  une forme sans changer la version fait échouer le test.
- Toutes les énumérations publiques du contrat sont `#[non_exhaustive]`.
- **Additif (A14)** : rien de public n'est retiré tant que le backend en dépend —
  `InteractiveClient`, `clone_stdin_sender`, `take_sdk_control_receiver`, `MockTransport`,
  `nexus_claude::memory`, `find_claude_cli`, `cli_download::*`, les types `Hook*`.
- Features du crate `nexus-claude` :

| Feature | Contenu | Par défaut |
|---|---|---|
| (aucune) | `agent/` (types, traits, registre), `providers/claude_code/` | oui |
| `auto-download`, `memory` | existantes, inchangées | `auto-download` oui |
| `testkit` | `testkit/` : conformité, `ScriptedProvider`, rejeu de transcriptions | non (`dev-dependencies` du backend) |
| `provider-native` | EXISTE : client HTTP + SSE de `model/` (`reqwest` : `guard`, `sse`, `wire`, `openai`), `providers/native/` ; les types, `quirks` et `pricing` de `model/` sont toujours compilés (le registre les porte) | non |
| `provider-codex` | EXISTE : `providers/codex/` (`CodexProvider` sur `codex app-server`, surface stable ; aucune dépendance de plus, le processus passe par `transport::spawn`) ; `src/bin/fake_codex.rs` ; schéma versionné et transcriptions dans `tests/transcripts/codex/<version>/` | non |
| `provider-acp` | EXISTE : `providers/acp/` (`AcpProvider` client générique de l'Agent Client Protocol, JSON-RPC stdio ; aucune dépendance de plus, le processus passe par `transport::spawn`) ; `src/bin/fake_acp.rs` ; schéma versionné et transcriptions dans `tests/transcripts/acp/<version du protocole>/` | non |

- Côté backend : `nexus-claude = { …, features = ["memory", "auto-download", "provider-native",
  "provider-codex", "provider-acp"] }` et `features = ["testkit"]` en `dev-dependencies`. Pendant
  l'intégration : surcharge locale non commitée `[patch]` vers le worktree nexus (B3) ; l'épingle
  `rev` n'est montée qu'à la fin, sur un sha poussé de `integration/harness-multi-provider`.
- Faux exécutables (`fake_claude`, `fake_openai`, `fake_codex` (existe), `fake_acp` (existe)) : binaires du crate,
  non construits pour un crate dépendant. Le backend teste par `testkit::ScriptedProvider` et par
  `testkit::claude_code_replay(transcript)` (provider Claude monté sur un transport de rejeu, avec
  capture de stdin).

## 17. Ce que chaque couloir consomme

- **Backend** : §2–§11 pour `ChatManager` sur `AgentSession` ; §13 pour le résolveur (le registre
  est celui de nexus) ; §14 pour `agent_event_to_chat_event` ; §15 pour supprimer ses JSON écrits à
  la main ; §7 pour le statut HTTP et le `code` d'erreur (`code` = `kind`).
- **Frontend** : §5 (forme JSON de `capabilities`, valeurs `snake_case`), §6 (forme JSON de
  `tool_policy`, modes neutres), §7 (`kind` → carte d'erreur), `Cost.basis` (§4) pour l'affichage
  du coût par base, `ToolCategory` / `canonical` pour le registre de rendu.
- Exemple de `capabilities` (Claude Code) :
  ```json
  {"interactive_permissions":true,"permission_scopes":["once","session","always"],"sandbox":"none",
   "secret_isolation":true,"per_session_mcp":true,"hooks":"in_protocol","subagents":"nested",
   "compaction_signal":true,"thinking":true,"images":true,"tools":true,
   "context_window":{"value":200000,"source":"reported"},"set_model_live":true,
   "native_question":true,"tool_cancel":true,"background_tasks":true,"resume":true,"cost":"reported"}
  ```
- Exemple de `done` :
  ```json
  {"type":"done","stop_reason":"completed","subtype":"success","is_error":false,"result_text":"ok",
   "usage":{"input_tokens":12,"output_tokens":3,"by_model":[]},"cost":{"usd":0.0004,"basis":"reported"},
   "duration_ms":812,"num_turns":1,"provider_session_id":"…"}
  ```
- Exemple de `done` avec cause classée (v2, `done.error` : objet `ProviderError` avec `kind` ;
  absent quand `is_error` est faux ou que la cause n'est pas classée ; instantané :
  `tests/snapshots/agent_contract_v2.json`, entrée `done_with_error`) :
  ```json
  {"type":"done","stop_reason":"error","is_error":true,"result_text":"Overloaded",
   "error":{"kind":"overloaded"},"usage":{"input_tokens":12,"output_tokens":0,"by_model":[]},
   "cost":{"usd":null,"basis":"unknown"},"duration_ms":812,"num_turns":1}
  ```
