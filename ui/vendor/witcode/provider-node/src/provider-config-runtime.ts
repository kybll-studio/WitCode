import {
  ProviderConfigService,
  type ProviderConfigLayerSnapshot,
  type ProviderConfigLayerUpdate,
} from "@witcode/provider";
import { NodeWitCodeBuiltinProviderConfigSource } from "./witcode-builtin-provider-config-source.js";
import {
  EndpointScopedWitCodeBuiltinSource,
  type EndpointScopedWitCodeBuiltinSourceOptions,
} from "./endpoint-scoped-witcode-builtin-source.js";
import {
  WitCodeBuiltinRemoteSynchronizer,
  type WitCodeBuiltinRemoteSynchronizerOptions,
  type WitCodeBuiltinRefreshResult,
} from "./witcode-builtin-remote-synchronizer.js";
import {
  NodePersonalProviderConfigRepository,
  type PersonalProviderConfigRecoveryEvent,
} from "./personal-provider-config-repository.js";

export interface NodeProviderConfigRuntimeOptions {
  readonly witcodeBuiltinFilePath: string;
  readonly witcodeBuiltinActiveFilePath?: string;
  readonly witcodeBuiltinRemote?: Omit<WitCodeBuiltinRemoteSynchronizerOptions, "source">;
  readonly witcodeBuiltinEnvironment?: Omit<
    EndpointScopedWitCodeBuiltinSourceOptions,
    "bundledFilePath"
  >;
  readonly onWitCodeBuiltinRefreshError?: (error: unknown) => void;
  readonly onPersonalConfigRecovery?: (event: PersonalProviderConfigRecoveryEvent) => void;
  readonly onPersonalConfigPollingError?: (error: unknown) => void;
  readonly personalFilePath: string;
  readonly personalPollingIntervalMs?: number | false;
  readonly importLegacy?: (
    witcodeBuiltin: ProviderConfigLayerSnapshot,
  ) => Promise<ProviderConfigLayerUpdate | null>;
  readonly watch?: boolean;
}

/** 组装一个 Node.js 进程内共享的 WitCode Built-in/Personal Config 运行边界。 */
export class NodeProviderConfigRuntime {
  readonly configService: ProviderConfigService;
  readonly #witcodeBuiltinSource:
    | NodeWitCodeBuiltinProviderConfigSource
    | EndpointScopedWitCodeBuiltinSource;
  readonly #personalRepository: NodePersonalProviderConfigRepository;
  readonly #remoteSynchronizer?: WitCodeBuiltinRemoteSynchronizer;
  readonly #onRemoteRefreshError?: (error: unknown) => void;
  #startPromise: Promise<void> | null = null;
  #disposed = false;
  readonly #checkListeners = new Set<() => Promise<void>>();
  #checkTimer: ReturnType<typeof setInterval> | null = null;
  #checkInFlight: Promise<void> | null = null;

  constructor(options: NodeProviderConfigRuntimeOptions) {
    this.#witcodeBuiltinSource = options.witcodeBuiltinEnvironment
      ? new EndpointScopedWitCodeBuiltinSource({
          bundledFilePath: options.witcodeBuiltinFilePath,
          ...options.witcodeBuiltinEnvironment,
        })
      : new NodeWitCodeBuiltinProviderConfigSource({
          bundledFilePath: options.witcodeBuiltinFilePath,
          activeFilePath: options.witcodeBuiltinActiveFilePath,
          watch: options.watch,
        });
    this.#remoteSynchronizer =
      options.witcodeBuiltinRemote &&
      this.#witcodeBuiltinSource instanceof NodeWitCodeBuiltinProviderConfigSource
        ? new WitCodeBuiltinRemoteSynchronizer({
            source: this.#witcodeBuiltinSource,
            ...options.witcodeBuiltinRemote,
          })
        : undefined;
    this.#onRemoteRefreshError = options.onWitCodeBuiltinRefreshError;
    this.#personalRepository = new NodePersonalProviderConfigRepository({
      filePath: options.personalFilePath,
      onRecovery: options.onPersonalConfigRecovery,
      onPollingError: options.onPersonalConfigPollingError,
      pollingIntervalMs: options.personalPollingIntervalMs,
      ...(options.importLegacy
        ? {
            importLegacy: async () => options.importLegacy!(await this.#witcodeBuiltinSource.read()),
          }
        : {}),
    });
    this.configService = new ProviderConfigService({
      witcodeBuiltinSource: this.#witcodeBuiltinSource,
      personalRepository: this.#personalRepository,
    });
  }

  resolveWitCodeBuiltinActiveFilePath(): Promise<string> {
    return this.#witcodeBuiltinSource instanceof NodeWitCodeBuiltinProviderConfigSource
      ? Promise.resolve(this.#witcodeBuiltinSource.activeFilePath)
      : this.#witcodeBuiltinSource.resolveActiveFilePath();
  }

  get personalRepository(): import("@witcode/provider").PersonalProviderConfigRepository {
    return this.#personalRepository;
  }

  /** Environment 同一周期检查中恢复未对齐依赖，不被下载 TTL 或失败挡住。 */
  onDidCheckWitCodeBuiltin(listener: () => Promise<void>): () => void {
    this.#checkListeners.add(listener);
    return () => this.#checkListeners.delete(listener);
  }

  start(): Promise<void> {
    if (this.#disposed) throw new Error("NodeProviderConfigRuntime 已 dispose");
    if (this.#startPromise) return this.#startPromise;
    const startPromise = this.configService.read().then(() => {
      if (this.#disposed) return;
      void this.#checkBackground();
      // Managed Worker 无下载配置也无恢复 owner，不建立周期任务。
      if (
        this.#remoteSynchronizer ||
        this.#witcodeBuiltinSource instanceof EndpointScopedWitCodeBuiltinSource ||
        this.#checkListeners.size > 0
      ) {
        this.#checkTimer = setInterval(() => {
          void this.#checkBackground();
        }, 60_000);
        this.#checkTimer.unref?.();
      }
    });
    this.#startPromise = startPromise;
    void startPromise.catch(() => {
      if (this.#startPromise === startPromise) this.#startPromise = null;
    });
    return startPromise;
  }

  refreshWitCodeBuiltin(options?: { readonly force?: boolean }): Promise<WitCodeBuiltinRefreshResult> {
    if (this.#disposed) return Promise.resolve("disposed");
    if (this.#witcodeBuiltinSource instanceof EndpointScopedWitCodeBuiltinSource) {
      return this.#witcodeBuiltinSource.refresh(options);
    }
    return this.#remoteSynchronizer?.refresh(options) ?? Promise.resolve("skipped");
  }

  #checkBackground(): Promise<void> {
    if (this.#disposed) return Promise.resolve();
    if (this.#checkInFlight) return this.#checkInFlight;
    const check = Promise.allSettled([
      this.refreshWitCodeBuiltin(),
      ...[...this.#checkListeners].map((listener) => Promise.resolve().then(listener)),
    ])
      .then((results) => {
        if (this.#disposed) return;
        for (const result of results)
          if (result.status === "rejected") this.#onRemoteRefreshError?.(result.reason);
      })
      .finally(() => {
        if (this.#checkInFlight === check) this.#checkInFlight = null;
      });
    this.#checkInFlight = check;
    return check;
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    if (this.#checkTimer) clearInterval(this.#checkTimer);
    this.#checkTimer = null;
    this.#checkListeners.clear();
    this.#remoteSynchronizer?.dispose();
    this.configService.dispose();
    this.#personalRepository.dispose();
    this.#witcodeBuiltinSource.dispose();
  }
}

export function createNodeProviderConfigRuntime(
  options: NodeProviderConfigRuntimeOptions,
): NodeProviderConfigRuntime {
  return new NodeProviderConfigRuntime(options);
}
