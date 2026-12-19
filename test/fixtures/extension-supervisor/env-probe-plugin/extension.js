// Probe plugin used by witcode-host extension services wiring tests to verify
// that host proxy/CA settings are forwarded to the extension host child env.
// Written as plain ESM with zero dependencies.

export function activate(ctx) {
  ctx.commands.register("pid", () => ({ pid: process.pid }));

  ctx.commands.register("proxy-env", () => ({
    httpProxy: process.env.http_proxy ?? process.env.HTTP_PROXY ?? null,
    httpsProxy: process.env.https_proxy ?? process.env.HTTPS_PROXY ?? null,
    noProxy: process.env.no_proxy ?? process.env.NO_PROXY ?? null,
    caCert: process.env.NODE_EXTRA_CA_CERTS ?? null,
  }));
  ctx.log.info(`env-probe-plugin activated (pid=${process.pid})`);
}

export function deactivate() {}
