// Types de la configuration lymaille, générés par miryad-core 0.5
// (`cargo test -p vanyline-app --features ts-rs`, contrat `app/src/sessions/events.sdd`) —
// exposés par le paquet sous l'espace de nom `lymaille` (`export * as lymaille`) : le
// domaine de configuration de l'app porte déjà les noms `Provider`, `ModelProfile` et
// `Toolset` (`./config-domain`), une exportation à plat les masquerait silencieusement.
// NE PAS ÉDITER À LA MAIN : régénérer par miryad-core, puis aligner cette liste.

export type { ActivationBody } from './generated/lymaille/ActivationBody';
export type { AgentDefinition } from './generated/lymaille/AgentDefinition';
export type { AgentKind } from './generated/lymaille/AgentKind';
export type { AgentModel } from './generated/lymaille/AgentModel';
export type { CancelledBody } from './generated/lymaille/CancelledBody';
export type { CatalogContextModel } from './generated/lymaille/CatalogContextModel';
export type { ContextLevel } from './generated/lymaille/ContextLevel';
export type { ContextType } from './generated/lymaille/ContextType';
export type { ContextTypeModel } from './generated/lymaille/ContextTypeModel';
export type { CreateBody } from './generated/lymaille/CreateBody';
export type { HistoryBody } from './generated/lymaille/HistoryBody';
export type { ListBody } from './generated/lymaille/ListBody';
export type { McpServerModel } from './generated/lymaille/McpServerModel';
export type { ModelProfile } from './generated/lymaille/ModelProfile';
export type { ParamDecl } from './generated/lymaille/ParamDecl';
export type { PrivateAgentModel } from './generated/lymaille/PrivateAgentModel';
export type { PrivateToolsetModel } from './generated/lymaille/PrivateToolsetModel';
export type { ProfileModel } from './generated/lymaille/ProfileModel';
export type { Provider } from './generated/lymaille/Provider';
export type { ProviderLevel } from './generated/lymaille/ProviderLevel';
export type { ProviderModel } from './generated/lymaille/ProviderModel';
export type { ReplayMode } from './generated/lymaille/ReplayMode';
export type { ResumeBody } from './generated/lymaille/ResumeBody';
export type { RoleDecl } from './generated/lymaille/RoleDecl';
export type { RoleSpec } from './generated/lymaille/RoleSpec';
export type { SamplingParams } from './generated/lymaille/SamplingParams';
export type { SandboxLimits } from './generated/lymaille/SandboxLimits';
export type { SessionBody } from './generated/lymaille/SessionBody';
export type { SessionEvent } from './generated/lymaille/SessionEvent';
export type { SessionEventKind } from './generated/lymaille/SessionEventKind';
export type { SessionItem } from './generated/lymaille/SessionItem';
export type { SessionKind } from './generated/lymaille/SessionKind';
export type { SessionOutcome } from './generated/lymaille/SessionOutcome';
export type { Skill } from './generated/lymaille/Skill';
export type { TextBody } from './generated/lymaille/TextBody';
export type { Toolset } from './generated/lymaille/Toolset';
export type { ToolsetContext } from './generated/lymaille/ToolsetContext';
export type { ToolsetModel } from './generated/lymaille/ToolsetModel';
export type { TypeRequirement } from './generated/lymaille/TypeRequirement';
export type { UserContextModel } from './generated/lymaille/UserContextModel';
export type { JsonValue } from './generated/lymaille/serde_json/JsonValue';
