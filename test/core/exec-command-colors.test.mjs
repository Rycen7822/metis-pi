import test from "node:test";
import assert from "node:assert/strict";
import { stripVTControlCharacters as plain } from "node:util";
import { highlightBashScript } from "../../src/presentation/bash-lexer.ts";
import { makeRenderers } from "../../src/presentation/renderers.ts";
import { bindings, presentationSession, theme } from "../helpers/presentation.mjs";

const renderers = makeRenderers(
	bindings.makeText,
	bindings.expandHint,
	(code) => highlightBashScript(code.split("\n"), { kind: "truecolor" }).join("\n"),
	undefined,
	undefined,
	undefined,
	presentationSession(),
);

const renderBash = (args, ctx = { isPartial: false }) =>
	renderers.bash.renderCall(args, theme, ctx).render(120).join("\n");

const renderPowerShell = (args, ctx = { isPartial: false }) =>
	renderers.powershell.renderCall(args, theme, ctx).render(120).join("\n");

test("commands with side effects keep the full run display while pure formatting keeps exploration", () => {
	for (const command of [
		"cat files | xargs rm",
		"cat input | tee saved",
		"find . -delete",
		"find . -exec rm {} +",
		"cat input | sort -o saved",
		"cat input | sed -i 's/a/b/' target",
		"cat input | tr a-z A-Z > saved",
	]) {
		assert.match(plain(renderBash({ command })), /Ran /, command);
	}
	assert.match(plain(renderBash({ command: "cat input | head -n 3" })), /Read /);
	assert.match(plain(renderBash({ command: "find . -name '*.ts'" })), /Search \*\.ts in \./);
	assert.match(plain(renderBash({ command: "cat input", tty: true })), /Ran /, "tty: true must never fold into exploration");
});

test("structural/content search and fd share exploration labels without hiding execution", () => {
	for (const [command, verb] of [
		["rg needle src/", "Search"],
		["ast-grep run --pattern 'foo($$$ARGS)' --lang ts src/", "Search"],
		["ast-grep scan --inline-rules 'id: needle' src/", "Search"],
		["ast-grep --pattern=needle --lang ts --json src/", "Search"],
		["fd needle src/", "Find"],
		["fd", "Find"],
	]) {
		assert.match(plain(renderBash({ command })), new RegExp(`${verb} `), command);
	}
	for (const command of [
		"ast-grep run -p foo -r bar src/",
		"ast-grep scan --update-all",
		"ast-grep scan -i",
		"fd -x rm {}",
		"fd --exec-batch=rm",
		"fd needle src/ && npm test",
		"rg needle src/ > saved",
		"fd needle &> saved",
		"fg",
	]) {
		assert.match(plain(renderBash({ command })), /Ran /, command);
	}
});

test("dynamic Bash operands keep the original command; quoted braces are literal", () => {
	for (const command of [
		"rg -n 'work-record|work-open' webui/src/evertrace_web/{templates/index.html,static/app.js}",
		"rg needle ./src/*.js",
		'rg needle "$target"',
		"rg -n needle output-{1..3}.txt",
		"rg needle <(printf test)",
		"bash -lc 'rg needle webui/{templates/index.html,static/app.js}'",
	]) {
		assert.match(plain(renderBash({ command })), /Ran /, command);
	}
	assert.match(plain(renderBash({ command: "rg needle 'static/app.js}'" })), /Search needle in app\.js}/);
});

test("PowerShell commands never infer POSIX Bash exploration arguments", () => {
	for (const command of [
		"rg -n 'needle' D:\\dev\\temp\\templates\\index.html",
		"rg -n 'needle' @('./templates/index.html', './static/app.js')",
		"rg -n 'needle' $target",
		"rg needle ./templates/index.html",
	]) {
		assert.match(plain(renderPowerShell({ command })), /Ran /, command);
	}
});

test("background session_id operations render poll, interact, and stop titles cleanly", () => {
	assert.match(plain(renderBash({ session_id: 7 })), /Waited for background shell #7/);
	assert.match(plain(renderBash({ session_id: 7, stdin: "y\n" })), /Interacted with background shell #7/);
	assert.match(plain(renderBash({ session_id: 7, kill: true })), /Stopped background shell #7/);
});
