/**
 * Prime Agent Desktop GUI <-> Node gui-host shared protocol types.
 *
 * Strictly mirrors `src/protocol.rs` (Rust serde types with camelCase naming).
 * Do not import runtime packages here: this module is types plus small pure helpers
 * so both the Rust GPUI client (via JSON) and the Node bridge can use it safely.
 */

// ============================================================================
// 1. JSON-RPC envelopes
// ============================================================================

export interface RpcRequest {
  id: string;
  method: string;
  params: unknown;
}

export interface RpcError {
  code: string;
  message: string;
  data?: unknown;
}

export interface RpcResponse<T = unknown> {
  id: string;
  ok: boolean;
  result?: T;
  error?: RpcError;
}

export interface RpcEvent<T = unknown> {
  event: string;
  sessionId?: string;
  data: T;
}

// ============================================================================
// 2. Session, message blocks, attachments, and protocol updates
// ============================================================================

export interface ImageAttachment {
  mimeType: string;
  /** Base64-encoded image bytes (no `data:` URI prefix). */
  dataBase64?: string;
  /** Path on local disk. When dataBase64 is present, bridge may cache to disk and set path. */
  path?: string;
}

export interface SessionInfo {
  sessionId: string;
  activeSessionId?: string;
  sessionPath: string;
  name: string;
  cwd: string;
  model: string;
  provider?: string;
  thinkingLevel: string;
  /** Context usage percentage (0..100), or undefined/null when unknown (`--%`). */
  contextPercent?: number | null;
  parentSessionId?: string;
  isStreaming: boolean;
  isCompacting: boolean;
  /** e.g. "root" | "child" | "sibling". */
  role: string;
  children: SessionInfo[];
}

export interface TablePreview {
  columns: string[];
  rows: string[][];
}

export type MessageBlock =
  | {
      type: "user_text";
      text: string;
      images: ImageAttachment[];
    }
  | {
      type: "assistant_text";
      text: string;
    }
  | {
      type: "thinking";
      text: string;
      durationMs?: number;
    }
  | {
      type: "agent_message";
      direction: string;
      peerName: string;
      peerRole: string;
      peerSessionId: string;
      body: string;
      delivery: string;
      time: string;
    }
  | {
      type: "spawn";
      childSessionId: string;
      childName: string;
      task: string;
    }
  | {
      type: "code_cell";
      code: string;
      language: string;
      status: string;
      durationMs?: number;
      result?: string;
      stdout?: string;
      stderr?: string;
      persistentVars: string[];
      images: ImageAttachment[];
    }
  | {
      type: "image_card";
      path?: string;
      mimeType: string;
      dataBase64?: string;
      caption: string;
      width?: number;
      height?: number;
    }
  | {
      type: "diff_card";
      file: string;
      adds: number;
      dels: number;
      lines: string[];
    }
  | {
      type: "tool_call";
      name: string;
      summary: string;
      isError: boolean;
    }
  | {
      type: "extension_ui_request";
      requestId: string;
      kind: string;
      title: string;
      options: string[];
      payload: unknown;
    };

export type ProtocolUpdate =
  | {
      type: "append_text";
      text: string;
    }
  | {
      type: "append_thinking";
      text: string;
      durationMs?: number;
    }
  | {
      type: "append_block";
      block: MessageBlock;
    }
  | {
      type: "append_image";
      image: ImageAttachment;
    }
  | {
      type: "upsert_tool";
      toolCallId: string;
      name: string;
      summary: string;
      args?: unknown;
      output?: string;
      isError: boolean;
      status: string;
      codeBlock?: MessageBlock;
      images: ImageAttachment[];
    }
  | {
      type: "update_stats";
      contextPercent?: number | null;
      /** True when contextPercent is unknown and UI should display `--%`. */
      resetContextPercent: boolean;
      isStreaming?: boolean;
    }
  | {
      type: "spawn_child";
      childSessionId: string;
      childName: string;
      task?: string;
      status?: string;
    }
  | {
      type: "session_info";
      info: SessionInfo;
    }
  | {
      type: "agent_message";
      block: MessageBlock;
    }
  | {
      type: "extension_ui_request";
      block: MessageBlock;
    }
  | {
      type: "status_notice";
      level: string;
      message: string;
    }
  | {
      type: "clear_streaming";
    };

// ============================================================================
// 3. Inspect kernel interface types
// ============================================================================

export interface VarSummary {
  name: string;
  typeName: string;
  preview: string;
  shape?: string;
  isPinned: boolean;
  dirty: string;
  isImage: boolean;
  imagePngBase64?: string;
  isDataframe: boolean;
  tablePreview?: TablePreview;
}

export interface EvalResponse {
  ok: boolean;
  repr?: string;
  stdout?: string;
  error?: string;
}

// ============================================================================
// Slash commands
// ============================================================================

export type SlashAction =
  | {
      type: "rpc_method";
      method: string;
      params: Record<string, unknown>;
    }
  | {
      type: "send_prompt";
      text: string;
    };

/** 41 canonical builtin slash commands from core/slash-commands.ts. */
export const CANONICAL_BUILTIN_SLASH_COMMANDS: readonly string[] = [
  "settings",
  "model",
  "effort",
  "fast",
  "tier",
  "scoped-models",
  "export",
  "import",
  "share",
  "copy",
  "btw",
  "name",
  "session",
  "system-prompt",
  "logs",
  "traces",
  "context",
  "changelog",
  "update",
  "nightly",
  "hotkeys",
  "fork",
  "clone",
  "tree",
  "login",
  "logout",
  "mcp",
  "plugins",
  "new",
  "compact",
  "refine",
  "goal",
  "autonomous",
  "rlm-max-depth",
  "heartbeat",
  "heartbeats",
  "resume",
  "reload",
  "fullscreen",
  "speed",
  "quit",
] as const;

/** Official alias map from BUILTIN_SLASH_COMMAND_ALIASES. */
export const BUILTIN_SLASH_ALIASES: Readonly<Record<string, string>> = {
  clear: "new",
  usage: "context",
  thinking: "effort",
  rename: "name",
  side: "btw",
} as const;

/** Pure label formatter matching Rust `SessionInfo::context_label`. */
export function formatContextPercent(percent: number | null | undefined): string {
  return typeof percent === "number" && Number.isFinite(percent)
    ? `${Math.round(percent)}%`
    : "--%";
}
