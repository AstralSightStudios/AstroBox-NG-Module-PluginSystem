import type { Router } from "./navigation.js";

export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };

export interface AstroboxWebClient {
  readonly ready: Promise<void>;
  /** Publish the current page title and accept host back actions. */
  bindNavigation<Name extends string>(router: Router<Name>): () => void;
  request<T = JsonValue>(method: string, payload?: JsonValue): Promise<T>;
  on<T = JsonValue>(topic: string, listener: (payload: T) => void): () => void;
  close(): void;
}

export function connectAstroboxWeb(options?: { timeoutMs?: number }): AstroboxWebClient;
