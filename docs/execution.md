# 执行命令与进程会话

Metis 原地增强 Pi 内置的 `bash`（以及 Windows 上的 `powershell`），支持直接调用与 Codemode，工具访问仍受 Pi 的工具选择和权限约束。平台要求见[兼容性](compatibility.md)。

## 同步、交互与后台会话

- **普通一次性命令**：只传 `command`（不传 `tty` 与 `timeout`），直接走 Pi 原生 `bash` / `powershell` 同步等待直到退出。
- **超时转后台**：传入 `timeout`（秒）时，在 `timeout` 内结束会返回普通结果；超时后**不杀进程**，而是让出控制权并返回 `session_id`，让进程留在后台继续运行。
- **交互式 PTY**：传入 `tty: true` 时分配伪终端（Linux PTY / Windows ConPTY）并保持 stdin 打开，适用于 REPL、调试器、交互提示或需要发 `Ctrl+C`（`"\u0003"`）的程序；未传 `timeout` 时默认最多等 10 秒（输出停顿 2 秒即提前让出）。

下面是 Codemode 示例：

```js
const started = await tools.bash({ command: "python3 -i", tty: true });
const reply = await tools.bash({ session_id: started.session_id, stdin: "print(1 + 1)\n" });
const stopped = await tools.bash({ session_id: started.session_id, kill: true });
text([started.output, reply.output, stopped.output].join("\n"));
```

- 传 `session_id` 且省略 `stdin`（或 `stdin: ""`）可增量轮询后台新输出；非空 `stdin` 仅对 `tty: true` 启动的会话生效。
- 传 `session_id` + `kill: true` 可终止后台进程树并回收最终输出与退出码；退出会话、`/new` 或 `/reload` 时也会自动清理全部后台进程。

## 设置与输出

- `/execution` 保存全局 [执行设置](configuration.md#执行字段)。模型支持推理时，`autoReasoning` 可提供 `change_reasoning`；运行内的推理级别以起始级别为下限，结束时恢复。
- 增强路径的大命令输出可归档到会话旁的 `<sessionId>-blobs/`。输出是否完整以回执为准；启用 Condense 时，可按父调用 ID [读取嵌套结果](features/condense.md#原文与分页恢复)。
- Linux 非交互管道已启用原始归档时，清洗后的大输出可由 `metis_exec_bridge` 分段保存；分段写入失败时保留最多 64 Ki 个 UTF-16 码元的最新输出，并注明省略的偏移。
- Pi 本地的显示缓冲写入临时文件失败时，内存只保留最新输出尾部：每路最多 2 MiB，所有本地降级缓冲合计最多 16 MiB，按 UTF-16 计。
- 修改成功后立即执行命令，使用 `edit` 或 `write` 的 [`then_run`](features/action-fusion.md)。
- 使用 Codemode 返回图片时，将读取结果交给 `image()`：`image(await tools.read({ path: "image.png" }))`。
