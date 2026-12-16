import { join } from "node:path";
import { Logger } from "../system/logger.ts";
import { requireSuccess } from "../system/process.ts";

const pollMs = 2000;
const vrProcessNames = ["VRChat", "vrserver", "vrmonitor", "vrcompositor", "vrstartup"];
const qwenRuntimeDir = join(process.env.USERPROFILE ?? ".", "qwen4-local", "bin", "llama.cpp");

export interface QwenProcessSnapshot {
  vr: string[];
  qwenIds: number[];
}

interface QwenGuardDependencies {
  probe(): Promise<QwenProcessSnapshot>;
  kill(processId: number): void;
}

export interface QwenLoadPermission {
  allowed: boolean;
  reason: string;
}

/**
 * Keeps the local Qwen model off the GPU while VRChat or SteamVR runs. llama-swap's model start
 * script asks `loadPermission` before every load and refuses without an explicit yes, so Qwen also
 * cannot load while this service is down. The poll stops a model that was loaded before VR started,
 * or that was started without the script.
 */
export class QwenGuard {
  private readonly log: Logger;
  private readonly dependencies: QwenGuardDependencies;
  private timer?: ReturnType<typeof setInterval>;
  private checking = false;
  private probeFailing = false;

  constructor(
    logger: Logger,
    dependencies: QwenGuardDependencies = {
      probe: () => probeQwenProcesses(vrProcessNames, qwenRuntimeDir),
      kill: (processId) => process.kill(processId)
    }
  ) {
    this.log = logger.child("qwen-guard");
    this.dependencies = dependencies;
  }

  start(): void {
    void this.enforce();
    this.timer = setInterval(() => void this.enforce(), pollMs);
  }

  stop(): void {
    clearInterval(this.timer);
  }

  async loadPermission(): Promise<QwenLoadPermission> {
    try {
      const { vr } = await this.dependencies.probe();
      return vr.length > 0
        ? { allowed: false, reason: `VR is running (${vr.join(", ")})` }
        : { allowed: true, reason: "VRChat and SteamVR are not running" };
    } catch (error) {
      this.log.warn("Qwen load refused because the process check failed", { error: String(error) });
      return { allowed: false, reason: "RaphiiWinUtils could not check whether VR is running" };
    }
  }

  async enforce(): Promise<void> {
    if (this.checking) return;
    this.checking = true;
    try {
      const { vr, qwenIds } = await this.dependencies.probe();
      this.probeFailing = false;
      if (vr.length === 0) return;
      for (const processId of qwenIds) {
        try {
          this.dependencies.kill(processId);
          this.log.info("Unloaded Qwen because VR is running", { processId, vr });
        } catch (error) {
          this.log.warn("Could not stop a Qwen process", { processId, error: String(error) });
        }
      }
    } catch (error) {
      if (!this.probeFailing) this.log.warn("Qwen guard check failed", { error: String(error) });
      this.probeFailing = true;
    } finally {
      this.checking = false;
    }
  }
}

export async function probeQwenProcesses(
  vrNames: string[],
  runtimeDir: string
): Promise<QwenProcessSnapshot> {
  const names = vrNames.map(quote).join(", ");
  const { stdout } = await requireSuccess(
    "powershell.exe",
    [
      "-NoProfile",
      "-NonInteractive",
      "-Command",
      `$dir = ${quote(`${runtimeDir}\\`)}; foreach ($p in Get-Process) { ` +
        `if ($p.ProcessName -in @(${names})) { "vr $($p.ProcessName)" } ` +
        `elseif ($p.Path -and $p.Path.StartsWith($dir, 'OrdinalIgnoreCase')) { "qwen $($p.Id)" } }; 'done'`
    ],
    { timeoutMs: 10_000 }
  );
  const lines = stdout.split(/\r?\n/).map((line) => line.trim());
  // An incomplete listing must not read as "VR is not running".
  if (!lines.includes("done")) throw new Error("Windows process query returned no result");
  const valuesOf = (prefix: string) =>
    lines.filter((line) => line.startsWith(prefix)).map((line) => line.slice(prefix.length));
  return { vr: [...new Set(valuesOf("vr "))], qwenIds: valuesOf("qwen ").map(Number) };
}

function quote(value: string): string {
  return `'${value.replaceAll("'", "''")}'`;
}
