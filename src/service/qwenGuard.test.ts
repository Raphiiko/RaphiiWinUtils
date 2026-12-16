import assert from "node:assert/strict";
import { dirname } from "node:path";
import test from "node:test";
import { Logger } from "../system/logger.ts";
import { probeQwenProcesses, QwenGuard, type QwenProcessSnapshot } from "./qwenGuard.ts";

function guardWith(probe: () => Promise<QwenProcessSnapshot>) {
  const killed: number[] = [];
  const guard = new QwenGuard(new Logger("test", "error"), {
    probe,
    kill: (id) => {
      killed.push(id);
    }
  });
  return { guard, killed };
}

for (const name of ["VRChat", "vrserver", "vrmonitor"]) {
  void test(`refuses a load and stops Qwen while ${name} runs`, async () => {
    const { guard, killed } = guardWith(() => Promise.resolve({ vr: [name], qwenIds: [11, 12] }));
    assert.equal((await guard.loadPermission()).allowed, false);
    await guard.enforce();
    assert.deepEqual(killed, [11, 12]);
  });
}

void test("allows a load and leaves Qwen alone without VR", async () => {
  const { guard, killed } = guardWith(() => Promise.resolve({ vr: [], qwenIds: [11] }));
  assert.equal((await guard.loadPermission()).allowed, true);
  await guard.enforce();
  assert.deepEqual(killed, []);
});

void test("refuses a load when the process check fails", async () => {
  const { guard, killed } = guardWith(() => Promise.reject(new Error("query failed")));
  assert.equal((await guard.loadPermission()).allowed, false);
  await guard.enforce();
  assert.deepEqual(killed, []);
});

void test("the Windows process query finds VR names and Qwen runtime processes", async () => {
  const runtimeDir = dirname(process.execPath);
  const idle = await probeQwenProcesses(["no-such-process"], runtimeDir);
  assert.deepEqual(idle.vr, []);
  assert.ok(idle.qwenIds.includes(process.pid));

  const vr = await probeQwenProcesses(["NODE"], "C:\\no-such-dir");
  assert.deepEqual(vr, { vr: ["node"], qwenIds: [] });
});
