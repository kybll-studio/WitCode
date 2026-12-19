// Demo plugin for the standalone WitCode extension host.
// Written as plain ESM with zero dependencies.

let lastView = null;
let subscription = null;
let lastError = null;
let hangOnDeactivate = false;
const events = [];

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
  ctx.commands.register("echo", (call) => ({
    command: "echo",
    args: call.args ?? null,
    scope: call.scope,
    plugin: ctx.extension.id,
  }));

  ctx.commands.register("pid", () => ({ pid: process.pid }));

  ctx.commands.register("bump", (call) => {
    const args = call.args ?? {};
    if (args.clear) {
      ctx.slots.update("status", { text: null, tooltip: null, visible: null, badge: null }, args.scope);
      return { cleared: true };
    }
    ctx.slots.update(
      "status",
      {
        text: typeof args.text === "string" ? args.text : "ready",
        tooltip: typeof args.tooltip === "string" ? args.tooltip : undefined,
        badge: args.badge === undefined ? 1 : args.badge,
        visible: true,
      },
      args.scope,
    );
    return { ok: true, text: typeof args.text === "string" ? args.text : "ready" };
  });

  ctx.commands.register("crash", () => {
    process.kill(process.pid, "SIGKILL");
    return new Promise(() => {});
  });

  ctx.commands.register("hang", () => {
    // Block the event loop on purpose so the supervisor's liveness probe times out.
    for (;;) {
      // spin
    }
  });

  ctx.commands.register("never", () => new Promise(() => {}));

  ctx.commands.register("call-host", async (call) => {
    const args = call.args ?? {};
    if (typeof args.capability !== "string" || !args.capability) {
      return { ok: false, error: { code: "invalid-input", message: "args.capability is required" } };
    }
    try {
      const value = await invokeCapability(ctx, args.capability, args.input);
      return { ok: true, result: value === undefined ? null : value };
    } catch (error) {
      return { ok: false, error: describeError(error) };
    }
  });

  ctx.commands.register("notify", async (call) => {
    const args = call.args ?? {};
    const result = await ctx.notifications.show({
      title: typeof args.title === "string" ? args.title : "Demo notification",
      body: typeof args.body === "string" ? args.body : "Hello from demo-plugin",
    });
    return { ok: true, result: result === undefined ? null : result };
  });

  ctx.commands.register("list-sessions", async () => {
    const result = await ctx.sessions.listSessions({});
    return { ok: true, result: result === undefined ? null : result };
  });

  ctx.commands.register("open-view", async (call) => {
    const args = call.args ?? {};
    const viewId = typeof args.viewId === "string" ? args.viewId : "panel";
    try {
      await ctx.views.open(viewId, args.scope);
      return { ok: true };
    } catch (error) {
      return { ok: false, error: describeError(error) };
    }
  });

  ctx.commands.register("notify-view", (call) => {
    if (!lastView) {
      return { ok: false, error: { code: "conflict", message: "no view instance is open" } };
    }
    const args = call.args ?? {};
    const uri = typeof args.uri === "string" ? args.uri : `ui://${ctx.extension.id}/panel`;
    lastView.notify(uri);
    return { ok: true, instanceId: lastView.id, uri };
  });

  ctx.commands.register("subscribe-context", () => {
    if (!subscription) {
      subscription = ctx.context.onDidChange(
        (event) => {
          events.push(event);
        },
        (error) => {
          lastError = { code: error.code, message: error.message };
        },
      );
    }
    return { subscribed: true };
  });

  ctx.commands.register("unsubscribe-context", () => {
    subscription?.dispose();
    subscription = null;
    return { ok: true };
  });

  ctx.commands.register("last-events", () => ({ events: [...events], error: lastError }));

  ctx.commands.register("bad-slot", () => {
    try {
      ctx.slots.update("undeclared-item", { text: "nope" });
      return { ok: true };
    } catch (error) {
      return { ok: false, error: describeError(error) };
    }
  });

  ctx.commands.register("exit", () => {
    try {
      process.exit(3);
      return { ok: true };
    } catch (error) {
      return { ok: false, error: describeError(error) };
    }
  });

  ctx.commands.register("hang-deactivate", () => {
    hangOnDeactivate = true;
    return { ok: true };
  });

  ctx.views.register("panel", {
    entry: "./view.html",
    onDidOpen(view) {
      lastView = view;
      view.onDidClose(() => {
        if (lastView === view) lastView = null;
        ctx.log.info(`view closed: ${view.id}`);
      });
    },
    tools: {
      echo: {
        description: "Echo the supplied text with the view instance",
        inputSchema: {
          type: "object",
          properties: { text: { type: "string" } },
        },
        run(input, call) {
          return {
            echoed: typeof input.text === "string" ? input.text : null,
            instanceId: call.view.id,
            scope: call.view.scope,
          };
        },
      },
      fail: {
        description: "Always throws",
        run() {
          throw new Error("tool boom");
        },
      },
    },
    resources: {
      "demo://info": {
        mimeType: "application/json",
        read(call) {
          return JSON.stringify({ instanceId: call.view.id, viewId: call.view.viewId });
        },
      },
    },
  });

  ctx.log.info(`demo-plugin activated (pid=${process.pid})`);
}

export function deactivate() {
  subscription?.dispose();
  subscription = null;
  if (hangOnDeactivate) {
    for (;;) {
      // Block the event loop so the supervisor has to force kill the child.
    }
  }
  // eslint-disable-next-line no-console
  console.log("demo-plugin deactivated");
}
