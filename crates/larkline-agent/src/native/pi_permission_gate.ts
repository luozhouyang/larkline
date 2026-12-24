// Larkline built-in Pi permission gate.
// Loaded by larkline with `pi --extension <path>` for RPC sessions.
export default function (pi) {
  const allowedTools = new Set();

  pi.on("tool_call", async (event, ctx) => {
    const toolName = String(event.toolName || "unknown");
    if (toolName === "read") return undefined;
    if (allowedTools.has(toolName)) return undefined;

    if (!ctx.hasUI) {
      return { block: true, reason: "Pi permission UI unavailable; tool blocked" };
    }

    const detail = JSON.stringify(event.input ?? {}, null, 2);
    const choice = await ctx.ui.select(
      `Larkline permission: ${toolName}`,
      ["Allow once", "Allow always", "Deny"],
      { timeout: 300000, blockedKind: "permission" },
    );

    if (choice === "Allow once") return undefined;
    if (choice === "Allow always") {
      allowedTools.add(toolName);
      return undefined;
    }
    if (choice === "Deny") {
      return { block: true, reason: `Blocked by user: ${toolName} ${detail}` };
    }
    return { block: true, reason: "Permission request cancelled or timed out" };
  });
}
