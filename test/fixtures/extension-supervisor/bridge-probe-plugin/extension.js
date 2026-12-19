// Probe plugin used by witcode-host bridge / Stage A capability host tests.
// Written as plain ESM with zero dependencies.

const subscriptions = new Map();
const events = [];
const errors = [];

function describeError(error) {
  return {
    code: typeof error?.code === "string" ? error.code : "internal",
    message: error instanceof Error ? error.message : String(error),
  };
}

function invokeCapability(ctx, capability, input) {
  const dot = capability.indexOf(".");
  if (dot <= 0) throw Object.assign(new Error(`bad capability: ${capability}`), { code: "not-declared" });
  const namespace = capability.slice(0, dot);
  const name = capability.slice(dot + 1);
  const target = ctx[namespace];
  const fn = target?.[name];
  if (typeof fn !== "function") {
    throw Object.assign(new Error(`unknown capability: ${capability}`), { code: "not-declared" });
  }
  return fn.call(target, input);
}

export function activate(ctx) {
  ctx.commands.register("pid", () => ({ pid: process.pid }));

  ctx.commands.register("log", (call) => {
    const args = call.args ?? {};
    const message = typeof args.message === "string" ? args.message : "probe log";
    ctx.log.info(message);
    return { ok: true, message };
  });

  ctx.commands.register("crash", () => {
    process.kill(process.pid, "SIGKILL");
    return new Promise(() => {});
  });

  ctx.commands.register("call", async (call) => {
    const args = call.args ?? {};
    if (typeof args.capability !== "string" || !args.capability) {
      return { ok: false, error: { code: "invalid-input", message: "args.capability is required" } };
    }
    try {
      const input = Object.prototype.hasOwnProperty.call(args, "input") ? args.input : undefined;
      const value = await invokeCapability(ctx, args.capability, input);
      return { ok: true, result: value === undefined ? null : value };
    } catch (error) {
      return { ok: false, error: describeError(error) };
    }
  });

  ctx.commands.register("subscribe", (call) => {
    const args = call.args ?? {};
    const capability = args.capability;
    if (typeof capability !== "string" || capability.indexOf(".") <= 0) {
      return { ok: false, error: { code: "invalid-input", message: "args.capability is required" } };
    }
    if (subscriptions.has(capability)) return { ok: true, already: true };
    const dot = capability.indexOf(".");
    const namespace = capability.slice(0, dot);
    const name = capability.slice(dot + 1);
    const target = ctx[namespace]?.[name];
    if (typeof target !== "function") {
      return { ok: false, error: { code: "not-declared", message: `unknown capability: ${capability}` } };
    }
    const listener = (event) => {
      events.push({ capability, event: event === undefined ? null : event });
    };
    const onError = (error) => {
      errors.push({
        capability,
        code: typeof error?.code === "string" ? error.code : "internal",
        message: typeof error?.message === "string" ? error.message : String(error),
      });
    };
    try {
      const input = Object.prototype.hasOwnProperty.call(args, "input") ? args.input : undefined;
      const disposable = input === undefined ? target(listener, onError) : target(input, listener, onError);
      subscriptions.set(capability, disposable);
      return { ok: true };
    } catch (error) {
      return { ok: false, error: describeError(error) };
    }
  });

  ctx.commands.register("unsubscribe", (call) => {
    const args = call.args ?? {};
    if (typeof args.capability === "string") {
      const disposable = subscriptions.get(args.capability);
      if (disposable) {
        disposable.dispose();
        subscriptions.delete(args.capability);
      }
    } else {
      for (const disposable of subscriptions.values()) disposable.dispose();
      subscriptions.clear();
    }
    return { ok: true };
  });

  ctx.commands.register("last-events", () => ({ events: [...events], errors: [...errors] }));

  ctx.commands.register("open-view", async (call) => {
    const args = call.args ?? {};
    const viewId = typeof args.viewId === "string" ? args.viewId : "panel";
    try {
      const scope = Object.prototype.hasOwnProperty.call(args, "scope") ? args.scope : undefined;
      await ctx.views.open(viewId, scope);
      return { ok: true };
    } catch (error) {
      return { ok: false, error: describeError(error) };
    }
  });

  ctx.log.info(`bridge-probe-plugin activated (pid=${process.pid})`);
}

export function deactivate() {
  for (const disposable of subscriptions.values()) disposable.dispose();
  subscriptions.clear();
}
