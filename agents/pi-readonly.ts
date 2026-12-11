/**
 * scarn's read-only gate for pi (written by scarn to ~/.scarn/agents/pi-readonly.ts
 * and loaded with `-e` in read-only runs; edits to that copy are overwritten).
 *
 * Blocks every `bash` call unless each part of the command, split on `&&`, `||`,
 * `;`, `|`, `&` and newlines, starts with `cd`, `git`, `scarn tools`, `scarn kb` or
 * `scarn mem`, or, after a pipe, with `head`, `tail`, `grep`, `wc`, `sort` or `uniq`.
 * Backticks, `$(`, `<` and `>` are refused, except `2>/dev/null` and `2>&1`.
 *
 * A guard against mistakes, not a security boundary.
 */

import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const REASON = "scarn read-only run: only git, scarn tools/kb/mem, cd and read-only filters are allowed";
const COMMANDS = ["cd", "git", "scarn tools", "scarn kb", "scarn mem"];
const FILTERS = ["head", "tail", "grep", "wc", "sort", "uniq"];

function startsWith(part: string, names: string[]): boolean {
	return names.some((n) => part === n || (part.startsWith(n) && /\s/.test(part.charAt(n.length))));
}

export function allowed(command: string): boolean {
	const text = command.replace(/2>\/dev\/null|2>&1/g, " ");
	if (/[`<>]|\$\(/.test(text)) return false;
	// Separators kept: odd indices are `&&`, `||`, `;`, `|`, `&` or a newline.
	const pieces = text.split(/(&&|\|\||;|\||&|\n)/);
	let piped = false;
	for (let i = 0; i < pieces.length; i += 2) {
		const part = pieces[i].trim();
		if (part !== "" && !startsWith(part, COMMANDS) && !(piped && startsWith(part, FILTERS))) return false;
		if (part === "" && piped) return false;
		piped = pieces[i + 1] === "|";
	}
	return true;
}

export default function (pi: ExtensionAPI) {
	pi.on("tool_call", async (event) => {
		if (event.toolName !== "bash") return undefined;
		const command = String((event.input as { command?: unknown }).command ?? "");
		return allowed(command) ? undefined : { block: true, reason: REASON };
	});
}
