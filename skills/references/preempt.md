# Run Preempt（bytecode 执行期协作式抢占）

VM 执行 bytecode 时，在 safepoint/backedge 周期性消耗 fuel；fuel 耗尽进入慢路径，调用 preempt handler 决定是否抢占当前运行。用于执行配额、wall-clock deadline、周期性 yield。

## 概念区分（不要混用）

- **preempt（本机制）**：JS 正在执行时，在 VM safepoint 做协作式检查/抢占。
- **runtime termination interrupt**：`rt.interrupt(code)` / `rt.take_interrupt()`。语义是终止 runtime（如 `process.exit`），让 `run_async` 返回 `Interrupted`。不是 preempt。
- **event-loop wake / deadline waker**：`wake_handle.wake()` / `set_deadline_waker(...)`。用于唤醒已 park/sleep 的事件循环；不参与 JS 正在执行时的 safepoint 检查。

关系：preempt 与 waker 无直接关系。preempt 发生在 JS 正在执行时的 safepoint；waker 发生在 loop 已 park 时。wall-clock deadline 场景可间接组合：定时器到点后“置原子标记 +（若 park 中）wake”；preempt handler 在 safepoint 读标记并返回 true。wake 只负责叫醒停住的 loop，真正抢占仍在 safepoint。

## API

```rust
impl RuntimeImpl {
    pub fn set_preempt<F>(&mut self, fuel: u32, handler: F)
    where
        F: Fn(&RuntimeImpl) -> bool + 'static;

    pub fn unset_preempt(&mut self);
}
```

- `fuel`：两次 handler 检查之间的 safepoint 预算。`fuel == 0` **关闭** preempt（等价于 unset，不安装 handler）。
- `handler`：fuel 耗尽时在 VM safepoint 调用。返回 `true` 请求 preempt（引擎在 safepoint 中止当前运行）；返回 `false` 继续执行并按 `fuel` 重新装填计数器。
- preempt 检查由 VM 在 safepoint/backedge 自动执行；host 只需配置 `set_preempt`。
- preempt 触发后，engine 会设置 runtime interrupt flag（Exit code 取值为 shell SIGINT 的 130，仅作 sentinel，不是语义检查）。

## fuel 选择原则

`fuel` 的选择是平衡两端：

- **Large enough to keep per-opcode cost negligible**：handler 被调用的频率（每 `fuel` 个 safepoint）应足够小，避免每个 safepoint 都做 handler 调用。
- **Small enough to observe deadlines promptly**：handler 必须能在合理时间（与当前默认 `PREEMPT_FUEL_DEFAULT` = 10000）触发，让 wall-clock deadline 在合理粒度内生效。
当前默认 `PREEMPT_FUEL_DEFAULT = 10000`；选择时以 10000 为基准，可调大值（更少 handler 调用）或调小值（更早 deadline 检查）。

## 机制逻辑

1. **启用**：`set_preempt(fuel>0, handler)` 保存 handler 与 fuel。
2. **快路径**：每次 safepoint 递减 per-context fuel counter；未耗尽时不调 handler。
3. **慢路径**：counter 耗尽时重装 `fuel`，调用 handler。
4. **决策**：`false` 继续；`true` 在 safepoint 触发 preempt（协作式，不是 OS 异步打断 JS 现场）。
5. **关闭**：`set_preempt(0, _)` 或 `unset_preempt()`。

## handler 约束

- 在 VM safepoint 执行：必须轻量、无阻塞、不可重入执行 JS。
- 只做原子/普通状态读取与简单判断（如 deadline 是否到点）。
- 不做 GC/分配/锁等待/JS 调用/VM 内部可变操作。

## 定时器 vs 计数器

- bytecode 周期 preempt 主机制是 **fuel 计数器**：纯用户态、跨平台一致、无信号上下文限制，语义是执行量配额。
- 硬件/OS 定时器适合 wall-clock：到点后只置原子标记/唤醒，不能在 timer/信号回调里执行 VM 逻辑；safepoint 仍负责检查。
- 不要用 OS 中断 handler 直接做 VM preempt 判定。
