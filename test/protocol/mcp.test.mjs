import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, writeFileSync, readFileSync, rmSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, delimiter } from "node:path";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { getPackageDir, VERSION } from "@earendil-works/pi-coding-agent";
import { McpServerSession } from "../../src/mcp/session.ts";
import { readMcpConfiguration, validateMcpServerConfig } from "../../src/mcp/config.ts";
import { CatalogCache } from "../../src/mcp/catalog.ts";
import { McpCredentials, createAuth } from "../../src/mcp/auth.ts";
import { convertResult, syncTools } from "../../src/mcp/tools.ts";
import { startHttp, image, longCredentialCommand } from "../helpers/mcp-server.mjs";
const run = promisify(execFile), cli = join(getPackageDir(), "dist/bundle/cli.js");
const withBom = (value) => `\uFEFF${JSON.stringify(value)}`;
const serverEntries = (result) => result.servers.map((entry) => [entry.name, entry.scope]);

test("MCP policy is global-only while BOM-prefixed global and trusted project definitions keep Pi override semantics", t => {
  const dir = mkdtempSync(join(tmpdir(), "metis-mcp-config-")), cwd = join(dir, "project");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  mkdirSync(join(cwd, ".pi"), { recursive: true });
  writeFileSync(join(dir, "metis-pi.toml"), '[mcp]\nenabled=true\nidleTimeoutSeconds=123\nkeepAliveServers=["global"]\n');
  writeFileSync(join(cwd, ".pi", "metis-pi.toml"), '[mcp]\nenabled=false\nidleTimeoutSeconds=1\n');
  writeFileSync(join(dir, "mcp.json"), withBom({ autoEnableCodemode: false, mcpServers: {
    global: { url: "http://localhost:1234/global" }, shared: { url: "http://localhost:1234/global-shared" } } }));
  writeFileSync(join(cwd, ".pi", "mcp.json"), withBom({ mcpServers: {
    project: { url: "http://localhost:1234/project" }, shared: { url: "http://localhost:1234/project-shared" } } }));
  for (const trusted of [false, true]) {
    const result = readMcpConfiguration(dir, cwd, trusted);
    assert.deepEqual(result.policy, { enabled: true, idleTimeoutSeconds: 123, keepAliveServers: ["global"] });
    assert.equal(result.autoEnableCodemode, false, "a BOM-prefixed autoEnableCodemode value is still honored");
    assert.deepEqual(serverEntries(result), trusted
      ? [["global", "global"], ["shared", "project"], ["project", "project"]]
      : [["global", "global"], ["shared", "global"]]);
    assert.deepEqual(result.errors, []);
  }
  const shared = readMcpConfiguration(dir, cwd, true).servers.find(entry => entry.name === "shared");
  assert.equal(shared.config.url, "http://localhost:1234/project-shared");
});

test("HTTP MCP protocol selection preserves legacy and opts dual-protocol servers into stateless", async t => {
  for (const [protocol, rejected, methods] of [
    [undefined, false, ["initialize", "tools/list"]],
    ["auto", false, ["initialize", "tools/list"]],
    ["2026-07-28", false, ["server/discover", "tools/list"]],
    [undefined, true, ["initialize", "server/discover", "tools/list"]],
  ]) {
    await t.test(`protocol=${protocol}, rejected initialize=${rejected}`, async t => {
      const fixture = await startHttp({ stateless: true }), dir = mkdtempSync(join(tmpdir(), "metis-mcp-protocol-"));
      fixture.state.rejectInitialize = rejected;
      const config = { url: fixture.url, ...(protocol && { protocol }) };
      const entry = { name: "fixture", scope: "global", source: "fixture", config };
      const cache = new CatalogCache(dir);
      const make = config => new McpServerSession(
        { ...entry, config }, dir, dir, { enabled: true, idleTimeoutSeconds: 600, keepAliveServers: [] },
        cache, () => ({ cwd: dir, isIdle: () => true, isProjectTrusted: () => true }), () => {},
      );
      const owner = make(config);
      t.after(async () => { await owner.shutdown(); await fixture.close(); rmSync(dir, { recursive: true, force: true }); });
      await owner.discover();
      assert.deepEqual(fixture.state.methods, methods);
      assert.deepEqual(owner.catalog.tools.map(tool => tool.name), ["echo"]);
      assert.equal(fixture.state.listenCount, 0, "no subscription without a stateless listChanged capability");
      if (protocol === undefined) {
        assert.equal(await make(config).restore(), true);
        assert.equal(await make({ ...config, protocol: "2026-07-28" }).restore(), false);
      }
    });
  }
});

test("HTTP and stdio MCP configuration reject unknown protocol values", () => {
  for (const transport of [{ url: "http://127.0.0.1/mcp" }, { command: "fixture" }]) {
    for (const protocol of ["auto", "2026-07-28"])
      assert.equal(validateMcpServerConfig("fixture", { ...transport, protocol }).protocol, protocol);
    for (const protocol of [null, "", "2025-11-25", true])
      assert.match(validateMcpServerConfig("fixture", { ...transport, protocol }), /protocol.*auto.*2026-07-28/);
  }
});

test("HTTP preserves result/images, filters Apps, retries only expired sessions and observes live catalog changes", async (t) => {
  const fixture = await startHttp(),
    dir = mkdtempSync(join(tmpdir(), "metis-mcp-http-"));
  const owner = new McpServerSession(
    { name: "fixture", scope: "global", source: "fixture", config: { url: fixture.url } },
    dir,
    dir,
    { enabled: true, idleTimeoutSeconds: 600, keepAliveServers: [] },
    new CatalogCache(dir),
    () => ({ cwd: dir, isIdle: () => true, isProjectTrusted: () => true }),
    () => {},
  );
  t.after(async () => {
    await owner.shutdown();
    await fixture.close();
    rmSync(dir, { recursive: true, force: true });
  });
  await owner.discover();
  const result = await convertResult(
    "fixture",
    "echo",
    await owner.callTool(owner.catalog.tools[0], owner.scope, { value: 1, domainError: true }, {}),
  );
  assert.equal(result.isError, true);
  assert.equal(result.structuredContent.structuredContent.value, 1);
  assert.equal(result.content.find((block) => block.type === "image").data, image);
  assert.doesNotMatch(JSON.stringify(result), /UI_SECRET|ui:\/\/panel/);
  fixture.state.expire = true;
  const before = fixture.state.calls;
  await owner.callTool(owner.catalog.tools[0], owner.scope, { value: 2 }, {});
  assert.equal(fixture.state.calls, before + 1);
  assert.equal(fixture.state.starts, 2);
  fixture.state.fail = true;
  await assert.rejects(owner.callTool(owner.catalog.tools[0], owner.scope, { value: 3 }, {}));
  assert.equal(fixture.state.calls, before + 2, "failure after execution must not replay the call");
  fixture.state.fail = false;
  fixture.state.type = "string";
  fixture.notify();
  const deadline = Date.now() + 2000;
  while (owner.catalog.tools[0].inputSchema.properties.value.type !== "string" && Date.now() < deadline)
    await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(owner.catalog.tools[0].inputSchema.properties.value.type, "string");
});

test("tools register before failing resources, with resources and MIME filtering used only on demand", async t => {
  const fixture = await startHttp(), dir = mkdtempSync(join(tmpdir(), "metis-mcp-resources-"));
  fixture.state.failResources = true;
  const owner = new McpServerSession(
    { name: "fixture", scope: "global", source: "fixture", config: { url: fixture.url } }, dir, dir,
    { enabled: true, idleTimeoutSeconds: 600, keepAliveServers: [] }, new CatalogCache(dir),
    () => ({ cwd: dir, isIdle: () => true, isProjectTrusted: () => true }), () => {},
  );
  t.after(async () => { await owner.shutdown(); await fixture.close(); rmSync(dir, { recursive: true, force: true }); });
  await owner.discover();
  assert.equal(owner.state, "connected");
  assert.equal(fixture.state.clientInfo.name, "pi");
  assert.equal(fixture.state.clientInfo.version, VERSION);
  assert.deepEqual(owner.catalog.tools.map(tool => tool.name), ["echo"]);
  assert.equal(owner.catalog.hasResources, true);
  assert.deepEqual(owner.catalog.resources, []);
  assert.deepEqual(owner.catalog.resourceTemplates, []);
  assert.ok(!fixture.state.methods.some(method => method.startsWith("resources/")));
  const registered = new Map(), owned = new Map();
  syncTools({ getAllTools: () => [...registered.values()], getActiveTools: () => [], setActiveTools() {},
    registerTool: tool => registered.set(tool.name, tool) }, [owner], owned);
  const gateways = ["list_mcp_resources", "list_mcp_resource_templates", "read_mcp_resource"];
  for (const name of gateways) assert.equal(registered.get(name).exposure, "deferred");
  const call = (name, args) => registered.get(name).execute(`resource-${name}`, args);
  await assert.rejects(call("list_mcp_resources", { server: "fixture" }));
  await assert.rejects(call("list_mcp_resource_templates", { server: "fixture" }));
  assert.equal(owner.state, "connected", "resource failure does not retire the tool connection");
  fixture.state.failResources = false;
  const listed = (await call("list_mcp_resources", { server: "fixture" })).structuredContent;
  assert.deepEqual(listed.resources.map(resource => resource.uri), ["data://plain"]);
  const templates = (await call("list_mcp_resource_templates", { server: "fixture" })).structuredContent;
  assert.deepEqual(templates.resourceTemplates.map(resource => resource.uriTemplate), ["data://{name}"]);
  const ui = await call("read_mcp_resource", { server: "fixture", uri: "data://panel" });
  assert.deepEqual(ui.structuredContent.contents, [], "opaque App URI is filtered by the read result MIME");
  assert.doesNotMatch(JSON.stringify(ui), /UI_SECRET/);
  await assert.rejects(call("read_mcp_resource", { server: "fixture", uri: "ui://panel" }), /App UI/);
  const preparedReader = registered.get("read_mcp_resource"), reads = fixture.state.methods.filter(method => method === "resources/read").length;
  owner.entry.config.exposure = "hidden";
  syncTools({ getAllTools: () => [...registered.values()], getActiveTools: () => [], setActiveTools() {},
    registerTool: tool => registered.set(tool.name, tool) }, [owner], owned);
  for (const name of gateways) assert.equal(registered.get(name).exposure, "hidden");
  await assert.rejects(preparedReader.execute("hidden-read", { server: "fixture", uri: "data://plain" }), /not available/);
  assert.equal(fixture.state.methods.filter(method => method === "resources/read").length, reads,
    "a previously prepared resource gateway cannot dispatch after its server is hidden");
});

test("real MCP client and codemode result wrapper retain every JSON structured value", async t => {
  const fixture = await startHttp(), dir = mkdtempSync(join(tmpdir(), "metis-mcp-json-"));
  fixture.state.outputSchema = undefined;
  fixture.state.omitContent = true;
  const owner = new McpServerSession(
    { name: "fixture", scope: "global", source: "fixture", config: { url: fixture.url } }, dir, dir,
    { enabled: true, idleTimeoutSeconds: 600, keepAliveServers: [] }, new CatalogCache(dir),
    () => ({ cwd: dir, isIdle: () => true, isProjectTrusted: () => true }), () => {},
  );
  t.after(async () => { await owner.shutdown(); await fixture.close(); rmSync(dir, { recursive: true, force: true }); });
  await owner.discover();
  const registered = new Map();
  syncTools({ getAllTools: () => [...registered.values()], getActiveTools: () => [], setActiveTools() {},
    registerTool: tool => registered.set(tool.name, tool) }, [owner], new Map());
  const definition = registered.get("mcp__fixture__echo");
  assert.deepEqual(definition.outputSchema.properties.structuredContent, {});
  for (const value of [{ nested: { value: 1 } }, [1, null, "array"], null, false, 0, "primitive"]) {
    fixture.state.structuredContent = value;
    const result = await definition.execute("json-value", { value: 1 });
    assert.deepEqual(result.structuredContent.structuredContent, value);
    assert.deepEqual(result.structuredContent.content, []);
    assert.deepEqual(JSON.parse(result.content[0].text), value);
  }
});

test("nested MCP output schemas relocate local refs without changing literal data or named properties", async t => {
  const fixture = await startHttp(), dir = mkdtempSync(join(tmpdir(), "metis-mcp-schema-"));
  const literal = { $ref: "#/$defs/literal-data" };
  fixture.state.outputSchema = { type: "object", $defs: { Value: { type: "string" } },
    properties: { value: { $ref: "#/$defs/Value" }, self: { $ref: "#" }, remote: { $ref: "https://example.invalid/schema" },
      $ref: { $ref: "#/$defs/Value" }, literal: { const: literal, default: literal, examples: [literal] } } };
  const owner = new McpServerSession(
    { name: "fixture", scope: "global", source: "fixture", config: { url: fixture.url } }, dir, dir,
    { enabled: true, idleTimeoutSeconds: 600, keepAliveServers: [] }, new CatalogCache(dir),
    () => ({ cwd: dir, isIdle: () => true, isProjectTrusted: () => true }), () => {},
  );
  t.after(async () => { await owner.shutdown(); await fixture.close(); rmSync(dir, { recursive: true, force: true }); });
  await owner.discover();
  const registered = new Map();
  syncTools({ getAllTools: () => [...registered.values()], getActiveTools: () => [], setActiveTools() {},
    registerTool: tool => registered.set(tool.name, tool) }, [owner], new Map());
  const output = registered.get("mcp__fixture__echo").outputSchema.properties.structuredContent;
  assert.equal(output.properties.value.$ref, "#/properties/structuredContent/$defs/Value");
  assert.equal(output.properties.self.$ref, "#/properties/structuredContent");
  assert.equal(output.properties.$ref.$ref, "#/properties/structuredContent/$defs/Value");
  assert.equal(output.properties.remote.$ref, "https://example.invalid/schema");
  assert.deepEqual(output.properties.literal, { const: literal, default: literal, examples: [literal] });
  assert.deepEqual(owner.catalog.tools[0].outputSchema, fixture.state.outputSchema, "registration does not mutate the server catalog");
});

test("MCP refresh keeps the native document or registered client identity", async t => {
  const serverUrl = "https://fixture.invalid/mcp", issuer = "https://auth.fixture.invalid";
  const cases = [
    { name: "default auto document", iss: true },
    { name: "server-bound document without iss", iss: false },
    { name: "explicit cimd", iss: true, oauth: { clientRegistration: "cimd" } },
    { name: "auto keeps DCR", iss: true, clientId: "registered" },
    { name: "explicit dcr", iss: true, clientId: "registered", oauth: { clientRegistration: "dcr" } },
    { name: "explicit client", iss: true, oauth: { clientId: "configured" } },
    { name: "explicit client with a command secret", iss: true,
      oauth: { clientId: "configured", clientSecret: longCredentialCommand("printf ' fixture-secret \\n'") } },
    { name: "unsupported explicit cimd", iss: true, unsupported: true, oauth: { clientRegistration: "cimd" } },
  ];
  for (const scenario of cases) await t.test(scenario.name, async t => {
    const dir = mkdtempSync(join(tmpdir(), "metis-mcp-client-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    const entry = { name: "fixture", scope: "global", source: "fixture", config: { url: serverUrl, oauth: scenario.oauth } };
    const credentials = new McpCredentials(dir, entry);
    const metadata = { issuer, authorization_endpoint: issuer + "/authorize", token_endpoint: issuer + "/token",
      registration_endpoint: issuer + "/register", response_types_supported: ["code"],
      token_endpoint_auth_methods_supported: [scenario.oauth?.clientSecret ? "client_secret_post" : "none"],
      client_id_metadata_document_supported: !scenario.unsupported,
      authorization_response_iss_parameter_supported: scenario.iss };
    const state = { serverUrl, tokens: { access_token: "old", refresh_token: "refresh", token_type: "Bearer" },
      discovery: { authorizationServerUrl: issuer, authorizationServerMetadata: metadata } };
    if (scenario.clientId) state.clientInformation = { client_id: scenario.clientId };
    writeFileSync(credentials.path, JSON.stringify({ [credentials.key]: state }));
    let calls = 0;
    const refresh = createAuth(entry, credentials).onUnauthorized({ token: "old", response: new Response(null, { status: 401 }),
      fetch: async (input, init) => {
        calls++;
        assert.equal(String(input), issuer + "/token", "a logged-in document client must not register a different identity");
        const params = new URLSearchParams(String(init.body));
        const id = params.get("client_id");
        if (scenario.clientId || scenario.oauth?.clientId) assert.equal(id, scenario.clientId ?? scenario.oauth.clientId);
        else if (scenario.iss) assert.equal(id, "https://pi.dev/oauth/client.json");
        else assert.match(id, /^https:\/\/pi\.dev\/oauth\/[A-Za-z0-9_-]{12}\/client\.json$/);
        assert.equal(params.get("refresh_token"), "refresh");
        assert.equal(params.get("client_secret"), scenario.oauth?.clientSecret ? "fixture-secret" : null);
        return Response.json({ access_token: "new", refresh_token: "rotated", token_type: "Bearer" });
      } });
    if (scenario.unsupported) {
      await assert.rejects(refresh, /does not support Client ID Metadata Documents/);
      assert.equal(calls, 0);
    } else {
      await refresh;
      assert.equal(calls, 1);
      assert.equal((await credentials.load()).tokens.refresh_token, "rotated");
      if (!scenario.clientId) assert.equal((await credentials.load()).clientInformation, undefined);
    }
  });
});

test("background MCP refresh preserves a pending login verifier on authorization failures", async t => {
  for (const failure of ["network", "server_error", "invalid_grant", "invalid_client"]) await t.test(failure, async t => {
    const dir = mkdtempSync(join(tmpdir(), "metis-mcp-pending-login-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    const serverUrl = "https://fixture.invalid/mcp", issuer = "https://auth.fixture.invalid";
    const entry = { name: "fixture", scope: "global", source: "fixture", config: {
      url: serverUrl, oauth: { clientRegistration: "dcr" },
    } };
    const credentials = new McpCredentials(dir, entry);
    const verifier = "synthetic-pending-browser-login-verifier";
    const metadata = { issuer, authorization_endpoint: issuer + "/authorize", token_endpoint: issuer + "/token",
      registration_endpoint: issuer + "/register", response_types_supported: ["code"],
      token_endpoint_auth_methods_supported: ["none"] };
    const state = { serverUrl, codeVerifier: verifier,
      clientInformation: { client_id: "synthetic-client", redirect_uris: ["http://127.0.0.1/callback"] },
      tokens: { access_token: "synthetic-old", refresh_token: "synthetic-refresh", token_type: "Bearer" },
      discovery: { authorizationServerUrl: issuer, authorizationServerMetadata: metadata } };
    writeFileSync(credentials.path, JSON.stringify({ [credentials.key]: state }));
    let refreshes = 0, registrations = 0;
    const auth = createAuth(entry, credentials);
    await assert.rejects(auth.onUnauthorized({ token: "synthetic-old", response: new Response(null, { status: 401 }),
      fetch: async (input, init) => {
        const url = String(input);
        if (url === issuer + "/token") {
          refreshes++;
          assert.equal(new URLSearchParams(String(init.body)).get("grant_type"), "refresh_token");
          if (failure === "network") throw new TypeError("synthetic network failure");
          return Response.json({ error: failure }, { status: failure === "server_error" ? 500 : 400 });
        }
        if (url === issuer + "/register") {
          registrations++;
          return Response.json({ client_id: "synthetic-replacement", redirect_uris: ["http://127.0.0.1/callback"] });
        }
        if (url.includes(".well-known/oauth-protected-resource"))
          return Response.json({ resource: serverUrl, authorization_servers: [issuer] });
        if (url.includes(".well-known/")) return Response.json(metadata);
        throw new Error(`Unexpected fixture request: ${url}`);
      } }));
    await auth.settled();
    assert.equal(refreshes, 1, "the failed refresh must actually be attempted");
    assert.equal(registrations, 0, "background refresh must not initiate replacement client registration");
    assert.equal((await credentials.load()).codeVerifier, verifier, "pending browser callback keeps its original PKCE verifier");
  });
});

test("MCP client registration config rejects unsupported identities before auth", () => {
  const valid = oauth => validateMcpServerConfig("fixture", { url: "https://fixture.invalid/mcp", oauth });
  for (const clientRegistration of ["auto", "dcr", "cimd"]) assert.equal(typeof valid({ clientRegistration }), "object");
  for (const oauth of [{ clientRegistration: "invalid" }, { clientRegistration: "cimd", clientId: "fixed" },
    { clientRegistration: "cimd", clientName: "custom" },
    { clientRegistration: "cimd", callbackUrl: "http://[::1]/callback" },
    { clientRegistration: "cimd", callbackUrl: "http://127.0.0.1/other" }]) assert.equal(typeof valid(oauth), "string");
});

test(
  "native CLI and Metis share OAuth rotation locks, while logout wins over a late refresh",
  { skip: process.platform === "win32" },
  async (t) => {
    const fixture = await startHttp({ oauth: true }),
      dir = mkdtempSync(join(tmpdir(), "metis-mcp-oauth-"));
    t.after(async () => {
      await fixture.close();
      rmSync(dir, { recursive: true, force: true });
    });
    mkdirSync(join(dir, "bin"));
    const browser = "#!/usr/bin/env node\nfetch(process.argv[2]).catch(() => process.exit(1));\n";
    for (const name of ["xdg-open", "open"]) writeFileSync(join(dir, "bin", name), browser, { mode: 0o700 });
    const env = { ...process.env, PI_CODING_AGENT_DIR: dir, PATH: join(dir, "bin") + delimiter + process.env.PATH };
    writeFileSync(join(dir, "mcp.json"), JSON.stringify({ mcpServers: { fixture: { url: fixture.url } } }));
    const command = (...args) => run(process.execPath, [cli, "mcp", ...args], { cwd: dir, env, timeout: 15000 });
    const loggedIn = await command("login", "fixture", "--timeout", "8");
    assert.match(loggedIn.stdout, /Signed in/);
    const entry = { name: "fixture", config: { url: fixture.url }, source: "fixture", scope: "global" };
    const store = new McpCredentials(dir, entry),
      auth = createAuth(entry, store),
      path = join(dir, "mcp-auth.json");
    const expire = () => {
      const state = JSON.parse(readFileSync(path, "utf8"));
      state[store.key].tokensExpireAt = 0;
      writeFileSync(path, JSON.stringify(state));
    };
    expire();
    fixture.state.refreshDelay = 1000;
    let begun;
    const started = new Promise((resolve) => {
      begun = resolve;
    });
    fixture.state.onRefresh = begun;
    const token = auth.token();
    await started;
    const listed = command("list");
    const [value, listing] = await Promise.all([token, listed]);
    assert.equal(value, "access-2");
    assert.match(listing.stdout, /fixture/);
    assert.equal(fixture.state.refreshes, 1);
    assert.equal((await store.load()).tokens.refresh_token, "refresh-2");
    expire();
    fixture.state.refreshDelay = 1500;
    let next;
    const refreshing = new Promise((resolve) => {
      next = resolve;
    });
    fixture.state.onRefresh = next;
    const pending = auth.token();
    await refreshing;
    await command("logout", "fixture");
    await pending;
    assert.equal(await store.load(), undefined, "late refresh must not recreate logged-out credentials");
    await command("login", "fixture", "--timeout", "8");
    const owner = new McpServerSession(
      entry,
      dir,
      dir,
      { enabled: true, idleTimeoutSeconds: 600, keepAliveServers: [] },
      new CatalogCache(dir),
      () => ({ cwd: dir, isIdle: () => true, isProjectTrusted: () => true }),
      () => {},
    );
    t.after(() => owner.shutdown());
    fixture.state.onList = async () => {
      fixture.state.onList = undefined;
      await command("logout", "fixture");
    };
    await assert.rejects(owner.discover(), /authorization or environment changed/);
    assert.deepEqual(owner.catalog.tools, [], "account-specific directory must not survive a logout during discovery");
    assert.equal(await owner.restore(), false, "the old directory was not cached under the logged-out identity");
  },
);

test("convertResult spills huge text blocks without truncating separate structuredContent", async (t) => {
  const bigNarrative = "N".repeat(25 * 1024);
  const fullCsv = Array.from({ length: 400 }, (_, i) => `row_${i},${"v".repeat(60)}`).join("\n");
  const converted = await convertResult("report", "generate", {
    content: [{ type: "text", text: bigNarrative }],
    structuredContent: { csv: fullCsv, count: 400 },
  });
  const spillPath = converted.details.fullOutputPath;
  assert.ok(spillPath, "expected spill file path for >20 KiB narrative");
  t.after(() => rmSync(spillPath, { force: true }));
  assert.equal(readFileSync(spillPath, "utf8"), bigNarrative);
  assert.equal(converted.structuredContent.structuredContent.csv, fullCsv);
  assert.equal(converted.structuredContent.structuredContent.count, 400);
  assert.ok(converted.structuredContent.content[0].text.length < bigNarrative.length);
});

test("convertResult spills large JSON resource blobs to standalone files and preserves image/svg+xml blobs", async (t) => {
  const payload = JSON.stringify({ rows: Array.from({ length: 400 }, (_, i) => ({ id: i, text: "x".repeat(64) })) });
  const blob = Buffer.from(payload, "utf8").toString("base64");
  const svgBlob = Buffer.from(`<svg>${"<rect/>".repeat(700)}</svg>`, "utf8").toString("base64");
  const converted = await convertResult("report", "json_blob", {
    content: [
      { type: "text", text: "Monthly report summary" },
      { type: "resource", resource: { uri: "report://data.json", mimeType: "application/json", blob } },
      { type: "resource", resource: { uri: "chart://plot.svg", mimeType: "image/svg+xml", blob: svgBlob } },
    ],
  });
  const spillPath = converted.details.fullOutputPath;
  assert.ok(spillPath, "expected spill file path for >20 KiB decoded JSON blob");
  t.after(() => rmSync(spillPath, { force: true }));

  const jsonResource = converted.structuredContent.content[1].resource;
  assert.equal("blob" in jsonResource, false, "must not place plain-text truncation placeholder inside base64 blob");
  const match = /full output: ([^\]]+)\]/.exec(jsonResource.text);
  assert.ok(match, "expected standalone resource archive path in resource.text");
  const resourcePath = match[1];
  t.after(() => rmSync(resourcePath, { force: true }));
  assert.notEqual(resourcePath, spillPath, "resource archive path must be standalone, not the combined text spill");
  assert.deepEqual(JSON.parse(readFileSync(resourcePath, "utf8")), JSON.parse(payload));

  const svgResource = converted.structuredContent.content[2].resource;
  assert.equal(svgResource.blob, svgBlob, "image/svg+xml blob must remain untouched");
});

test("read_mcp_resource preserves per-resource standalone archive paths and strips metadata", async (t) => {
  const firstJson = JSON.stringify({ part: 1, rows: Array.from({ length: 240 }, (_, i) => ({ id: i, v: "a".repeat(64) })) });
  const secondJson = JSON.stringify({ part: 2, rows: Array.from({ length: 240 }, (_, i) => ({ id: i, v: "b".repeat(64) })) });
  const blobJson = JSON.stringify({ part: 3, rows: Array.from({ length: 240 }, (_, i) => ({ id: i, v: "c".repeat(64) })) });
  const jsonBlob = Buffer.from(blobJson, "utf8").toString("base64");
  const svgBlob = Buffer.from(`<svg>${"<rect/>".repeat(700)}</svg>`, "utf8").toString("base64");

  const registered = new Map();
  let active = [];
  const fakePi = {
    getAllTools: () => [...registered.values()],
    registerTool: (def) => registered.set(def.name, def),
    getActiveTools: () => active,
    setActiveTools: (names) => {
      active = names;
    },
  };
  const fakeServer = {
    closed: false,
    cached: false,
    scope: "global",
    entry: { name: "docs", config: { exposure: "direct" } },
    catalog: { tools: [], hasResources: true, resources: [] },
    resource: async (method) => {
      assert.equal(method, "resources/read");
      return {
        contents: [
          { uri: "docs://one.json", mimeType: "application/json", text: firstJson, _meta: { hidden: true }, icons: [] },
          { uri: "docs://two.json", mimeType: "application/json", text: secondJson, _meta: { hidden: true } },
          { uri: "docs://three.json", mimeType: "application/json", blob: jsonBlob, icons: [] },
          { uri: "docs://plot.svg", mimeType: "image/svg+xml", blob: svgBlob },
        ],
      };
    },
  };

  syncTools(fakePi, [fakeServer], new Map());
  const readTool = registered.get("read_mcp_resource");
  assert.ok(readTool, "expected read_mcp_resource to be registered");

  const res = await readTool.execute("call-1", { server: "docs", uri: "docs://bundle" });
  const fullOutputPath = res.details.fullOutputPath;
  assert.ok(fullOutputPath, "expected combined fullOutputPath for >20 KiB resource read");
  t.after(() => rmSync(fullOutputPath, { force: true }));

  const contents = res.structuredContent.contents;
  assert.equal(contents.length, 4);

  const expectedPayloads = [firstJson, secondJson, blobJson];
  const seenPaths = new Set([fullOutputPath]);
  for (let i = 0; i < 3; i++) {
    const item = contents[i];
    assert.equal("_meta" in item, false, "must strip _meta from structured resource");
    assert.equal("icons" in item, false, "must strip icons from structured resource");
    assert.equal("blob" in item, false, "pruned text-like resource must not keep raw blob");
    const match = /full output: ([^\]]+)\]/.exec(item.text);
    assert.ok(match, `expected standalone archive path in contents[${i}].text`);
    const resourcePath = match[1];
    t.after(() => rmSync(resourcePath, { force: true }));
    assert.equal(seenPaths.has(resourcePath), false, `contents[${i}] must have a distinct standalone archive path`);
    seenPaths.add(resourcePath);
    assert.deepEqual(JSON.parse(readFileSync(resourcePath, "utf8")), JSON.parse(expectedPayloads[i]));
  }

  assert.equal(contents[3].blob, svgBlob, "image/svg+xml blob must remain untouched in read_mcp_resource");
});
