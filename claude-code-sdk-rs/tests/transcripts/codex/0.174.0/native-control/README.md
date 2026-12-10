# Contrôle des sous-agents natifs — Codex 0.174.0

MESURÉ le 10/12/2026 sur macOS arm64, avec le binaire Homebrew `codex-cli 0.174.0`.
Ce sont des mesures offline du **vrai app-server**, pas des tours de modèle payants.
Aucun vrai identifiant, jeton OAuth ou serveur de provider n'est utilisé.

## Résultat

| Mode / opération | Témoin natif | Contrôle hôte | MCP factice |
|---|---|---|---|
| V1 / ouverture | `spawn_agent` rend un agent_id ; événement `spawnAgent` completed | outil absent, appel forgé refusé | `OFFLINE_MCP_OK` |
| V2 / ouverture | `spawn_agent` rend un task_name ; `list_agents` voit l'enfant running | outil absent, appel forgé refusé | `OFFLINE_MCP_OK` |
| V1 / reprise persistée | tour seedé puis thread/unload et thread/resume réussis | outil absent, appel forgé refusé | `OFFLINE_MCP_OK` |
| V2 / reprise persistée | tour seedé puis thread/unload et thread/resume réussis | outil absent, appel forgé refusé | `OFFLINE_MCP_OK` |

Le contrôle testé est **exactement** :

```text
-c agents.enabled=false
-c features.multi_agent_v2.disable_native_tools=true
```

Le témoin V1 emploie le modèle synthétique `offline-probe-v1` (métadonnées de
repli sans version imposée) ; le témoin V2 emploie `gpt-6.1-sol` (métadonnées
embarquées V2). Le faux endpoint répond aux deux : aucun de ces modèles n'est
appelé chez un provider. Le vieux booléen `multi_agent` reste volontairement
`true` dans cette matrice ; il ne constitue PAS le levier de retrait.

La garde V1 nécessite `agents.enabled=false`. Le champ `disable_native_tools`
seul est lu par la branche V2/V3. Les sources officielles du tag testé :
- [config/mod.rs](https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/core/src/config/mod.rs#L1722-L1755) : résolution de la version et veto agents.enabled hors activation explicite de V2.
- [spec_plan.rs](https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/core/src/tools/spec_plan.rs#L697-L711) : branche V1 distincte, garde disable_native_tools pour V2/V3.
- [feature_configs.rs](https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/features/src/feature_configs.rs#L431-L433) : contrôle natif dédié ; ce n'est pas le booléen historique de la feature.

## Rejouer sans auth

```sh
python3 reproduce.py
```

Python 3.11+, `codex` 0.174.0 sur PATH (ou `CODEX_CONTROL_TEST_PROGRAM`), et
autorisation de bind sur `127.0.0.1`. `zstd` n'est requis que si le CLI compresse
ses requêtes avec cet encodage. La sortie indique le répertoire temporaire des
résultats ; le script n'écrit **jamais** dans ce répertoire de fixtures.

Le script remplace HOME et CODEX_HOME, ne transmet qu'un environnement minimal,
configure un provider factice local avec une clé explicitement factice, démarre
`mcp_probe.py`, puis injecte **un seul** spawn par cas. Les réponses suivantes
sont terminales. Un watchdog de 170 s arrête uniquement les groupes de processus
créés par cette sonde. Les snapshots conservent les résultats de dispatch, jamais
les requêtes complètes, configs réelles, en-têtes HTTP ou valeurs d'auth.

Le refus exact est `unsupported call: multi_agent_v1spawn_agent` ou
`unsupported call: collaborationspawn_agent`. Les résumés ont conservé cette
orthographe observée. La liste d'outils de 0.174.0 se lit aussi dans
`input[type=additional_tools].tools`, pas seulement dans le champ tools principal.

## Portée

La première tentative de reprise sans tour seedé a rendu `no rollout found` ;
elle n'est PAS utilisée ici. Les deux snapshots `*_persisted_resume.json`
exigent `seed_completed=true` et `resumed=true`.

V3 partage la garde source avec V2, mais aucun modèle V3 n'a été exécuté ici.
La reprise mesurée est un vrai unload/resume dans le même app-server ; les
contrôles de relancement d'un processus distinct sont exercés séparément par
les tests factices `codex_conformance`. Les tests Rust du correctif ne sont pas
revendiqués verts tant que leur exécution n'a pas été constatée.

Ces mesures ne prouvent ni collaboration cross-provider de PO, ni relecture
cognitive, ni amélioration de qualité, ni résistance du sandbox à une écriture
réelle. `read_only` est testé séparément au niveau des paramètres de sandbox et
ne doit pas être confondu avec ce levier de sous-agents natifs.
