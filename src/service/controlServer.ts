import { Elysia, t } from "elysia";
import { node } from "@elysiajs/node";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import type { ControlConfig } from "../config/schema.ts";
import { launchDetached } from "../system/process.ts";
import { wallpaperRoutes } from "../wallpaper/wallpaperRoutes.ts";
import { WallpaperService } from "../wallpaper/wallpaperService.ts";
import { FileAudioMqttStateStore } from "../mqtt/audioMqttStateStore.ts";
import { Logger } from "../system/logger.ts";
import {
  AudioModeService,
  UnknownAudioMicError,
  UnknownAudioModeError
} from "./audioModeService.ts";
import {
  ChannelVolumeService,
  InvalidAudioVolumeError,
  UnknownAudioChannelError
} from "./channelVolumeService.ts";
import type { DictationMuteService } from "./dictationMuteService.ts";
import type { QwenGuard } from "./qwenGuard.ts";
import type { Updater } from "./updater.ts";
import type { PhotoshopUxpLink } from "../context/photoshopUxpLink.ts";

export class ControlServer {
  private static readonly dashboardHashes = new Set([
    "#home",
    "#audio",
    "#audio/apps",
    "#wallpapers"
  ]);
  private readonly log: Logger;
  private readonly config: ControlConfig;
  private readonly updater: Updater;
  private readonly audioModes: AudioModeService;
  private readonly channelVolumes: ChannelVolumeService;
  private readonly dictationMute: DictationMuteService;
  private readonly photoshop: PhotoshopUxpLink;
  private readonly qwenGuard: QwenGuard;
  private readonly logger: Logger;
  private app?: { stop: () => unknown };

  constructor(
    config: ControlConfig,
    updater: Updater,
    audioModes: AudioModeService,
    channelVolumes: ChannelVolumeService,
    dictationMute: DictationMuteService,
    photoshop: PhotoshopUxpLink,
    qwenGuard: QwenGuard,
    logger: Logger
  ) {
    this.config = config;
    this.photoshop = photoshop;
    this.qwenGuard = qwenGuard;
    this.updater = updater;
    this.audioModes = audioModes;
    this.channelVolumes = channelVolumes;
    this.dictationMute = dictationMute;
    this.logger = logger;
    this.log = logger.child("control");
  }

  start(): void {
    if (!this.config.enabled) {
      this.log.info("Control API disabled");
      return;
    }

    this.app = new Elysia({ adapter: node() })
      .use(wallpaperRoutes(new WallpaperService(this.logger), this.logger))
      // Dashboard shell. Read per request so editing the page needs no restart; it is one small
      // file on localhost.
      .get("/", async () => {
        const path = join(import.meta.dirname, "..", "web", "dashboard.html");
        return new Response(await readFile(path, "utf8"), {
          headers: { "content-type": "text/html; charset=utf-8" }
        });
      })
      // The Kipfel Bridge plugin, from inside Photoshop. Localhost-only like
      // the rest of this API, so it carries no token: a brush write is not
      // worth a credential when nothing off-box can reach the listener.
      .ws("/photoshop/ws", {
        parse: (_ws, message): unknown =>
          typeof message === "string" ? (JSON.parse(message) as unknown) : message,
        open: (ws) => this.photoshop.attach(ws.id, ws),
        message: (_ws, message) => this.photoshop.handle(message),
        close: (ws) => this.photoshop.detach(ws.id)
      })
      .get("/health", () => ({
        ok: true,
        service: "RaphiiWinUtils",
        updater: this.updater.getStatus()
      }))
      .post("/update/check", ({ set }) => {
        const accepted = this.updater.requestCheck("control-api");
        set.status = accepted ? 202 : 409;
        return {
          accepted,
          updater: this.updater.getStatus()
        };
      })
      .post(
        "/dashboard/open-browser",
        async ({ body, set }) => {
          try {
            await this.openDashboardInBrowser(body.hash);
            set.status = 202;
            return { accepted: true };
          } catch (error) {
            set.status = 500;
            this.log.error("Failed to open dashboard in browser", { error: String(error) });
            return { accepted: false, error: "Failed to open dashboard in browser" };
          }
        },
        {
          body: t.Object({
            hash: t.Optional(t.String())
          })
        }
      )
      .get("/qwen/load-permission", () => this.qwenGuard.loadPermission())
      .get("/dictation-mute", () => this.dictationMute.getStatus())
      .post(
        "/dictation-mute",
        async ({ body }) => {
          await this.dictationMute.setEnabled(body.enabled);
          return this.dictationMute.getStatus();
        },
        {
          body: t.Object({
            enabled: t.Boolean()
          })
        }
      )
      .get("/audio/modes", async () => {
        // The confirmed mode and mic are persisted by the MQTT sync; reading the same file keeps
        // the dashboard honest without new plumbing.
        const saved = await new FileAudioMqttStateStore().load();
        return {
          modes: this.audioModes.listModes(),
          active: saved.mode ?? null,
          mics: this.audioModes.listMics(),
          activeMic: saved.mic ?? null
        };
      })
      .get("/audio/volumes", () => ({
        channels: this.channelVolumes.listStates().map((state) => ({
          name: state.channelName,
          volumePercent: state.endpoint.volumePercent,
          muted: state.muted
        }))
      }))
      .ws("/audio/volumes/ws", {
        parse: (_ws, message) =>
          typeof message === "string"
            ? (JSON.parse(message) as {
                channel: string;
                volumePercent: number;
                sequence: number;
              })
            : (message as { channel: string; volumePercent: number; sequence: number }),
        body: t.Object({
          channel: t.String(),
          volumePercent: t.Integer({ minimum: 0, maximum: 100 }),
          sequence: t.Integer({ minimum: 0 })
        }),
        message: async (ws, message) => {
          try {
            await this.channelVolumes.setVolume(message.channel, message.volumePercent);
            ws.send(
              JSON.stringify({
                type: "volume-applied",
                channel: message.channel,
                volumePercent: message.volumePercent,
                sequence: message.sequence
              })
            );
          } catch (error) {
            this.log.error("Failed to set streamed audio channel volume", {
              channel: message.channel,
              error: String(error)
            });
            ws.send(
              JSON.stringify({
                type: "volume-error",
                channel: message.channel,
                sequence: message.sequence,
                error:
                  error instanceof UnknownAudioChannelError ||
                  error instanceof InvalidAudioVolumeError
                    ? error.message
                    : "Failed to set audio channel volume"
              })
            );
          }
        }
      })
      .get("/audio/apps", async () => ({
        channels: this.channelVolumes.configuredChannelNames(),
        defaultChannel: this.channelVolumes.defaultChannelName(),
        apps: await this.channelVolumes.listApps()
      }))
      .post(
        "/audio/apps/channel",
        async ({ body, set }) => {
          try {
            await this.channelVolumes.setAppChannel(body.path, body.channel);
            return { applied: true };
          } catch (error) {
            set.status = error instanceof UnknownAudioChannelError ? 400 : 500;
            this.log.error("Failed to route app audio", {
              path: body.path,
              channel: body.channel,
              error: String(error)
            });
            return { applied: false, error: String((error as Error).message ?? error) };
          }
        },
        { body: t.Object({ path: t.String(), channel: t.String() }) }
      )
      .get(
        "/audio/apps/icon",
        async ({ query, set }) => {
          try {
            const icon = await this.channelVolumes.appIcon(query.path);
            if (!icon) {
              set.status = 404;
              return { error: "App has no icon" };
            }
            return new Response(Buffer.from(icon, "base64"), {
              headers: { "content-type": "image/png", "cache-control": "max-age=86400" }
            });
          } catch (error) {
            set.status = 404;
            return { error: String((error as Error).message ?? error) };
          }
        },
        { query: t.Object({ path: t.String() }) }
      )
      .post("/audio/modes/:id", async ({ params, set }) => {
        try {
          const mode = await this.audioModes.applyMode(params.id);
          return {
            applied: true,
            mode
          };
        } catch (error) {
          if (error instanceof UnknownAudioModeError) {
            set.status = 404;
            return {
              applied: false,
              error: error.message
            };
          }

          set.status = 500;
          this.log.error("Failed to apply audio mode", { error: String(error) });
          return {
            applied: false,
            error: "Failed to apply audio mode"
          };
        }
      })
      .post("/audio/mics/:id", async ({ params, set }) => {
        try {
          return { applied: true, mic: await this.audioModes.applyMic(params.id) };
        } catch (error) {
          if (error instanceof UnknownAudioMicError) {
            set.status = 404;
            return { applied: false, error: error.message };
          }

          set.status = 500;
          this.log.error("Failed to apply audio mic", { error: String(error) });
          return { applied: false, error: "Failed to apply audio mic" };
        }
      })
      .post("/audio/volumes/:name", async ({ params, body, set }) => {
        const volumePercent = (body as { volumePercent?: unknown } | undefined)?.volumePercent;
        try {
          await this.channelVolumes.setVolume(params.name, Number(volumePercent));
          set.status = 202;
          return { accepted: true };
        } catch (error) {
          if (
            error instanceof UnknownAudioChannelError ||
            error instanceof InvalidAudioVolumeError
          ) {
            set.status = 400;
            return { accepted: false, error: error.message };
          }

          set.status = 500;
          this.log.error("Failed to set audio channel volume", { error: String(error) });
          return { accepted: false, error: "Failed to set audio channel volume" };
        }
      })
      .listen({
        hostname: this.config.host,
        port: this.config.port
      });

    this.log.info("Control API listening", {
      host: this.config.host,
      port: this.config.port
    });
  }

  stop(): void {
    this.app?.stop();
    this.app = undefined;
  }

  private async openDashboardInBrowser(hash?: string): Promise<void> {
    const url = new URL(`http://${this.config.host}:${this.config.port}/`);
    const safeHash = hash && ControlServer.dashboardHashes.has(hash) ? hash : "#home";
    url.hash = safeHash;
    await launchDetached("cmd.exe", ["/c", "start", "", url.toString()], {
      windowsHide: true
    });
  }
}
