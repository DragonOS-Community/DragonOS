# 线程的直接子进程列表

`/proc/<pid>/task/<tid>/children` 是只读 procfs 文件，列出指定线程的自然子进程。
每个 ID 后有一个空格，无额外换行；没有子进程时为空。ID 按该 proc 挂载所属的
PID namespace 表示。尚未回收的僵尸仍在列表中，完成回收后移除。

语义参考 Linux 6.6 `fs/proc/array.c` 中的 `get_children_pid()` 与
`children_seq_show()`：
https://github.com/torvalds/linux/blob/v6.6/fs/proc/array.c#L670-L769

## 实现与生命周期

`ChildrenFileOps` 复用 `proc_seq_operation` 支持短读、EOF 和按字节 seek。
内部游标记录线程组成员下标和该成员 children 列表的槽位。稳定列表的一次顺序读取
只遍历每个成员和槽位一次。线程组组长通常保存 fork 产生的索引，重新托管也可能把
子进程交给其他成员。按 `fork_parent_pcb` 过滤，ptrace 的等待关系不参与判断。

每次获取 `PTRACE_RELATION_LOCK` 最多检查一个成员的 32 个槽位。通过目标任务
取得共享 PID namespace，避免访问已分离 PID 的兄弟线程。挂载视图与该 namespace
相同则直接使用索引中的编号，否则在锁内转换。栈上暂存 32 个编号，解锁后直接写入
可复用的 seq 缓冲区。整批都属于其他线程时继续扫描。无需分配线程组快照、
每批 PID 向量或逐项字符串，也不增加进程常驻字段。

目标任务消失时结束枚举，已缓冲字节仍可读完。与 Linux 一样，跨批次的退出和
重新托管可能改变列表位置，读取不保证原子快照。

`CLONE_PARENT`/`CLONE_THREAD` 和非组长线程 exec 的身份交接必须分别继承
`wait_parent_pcb` 与 `fork_parent_pcb`，不能用组长级 `real_parent_pcb` 覆盖它们。
线程退出后，既有重新托管路径更新父指针和索引，列表随之反映新的归属。

## 回归与 LMbench

`user/apps/tests/dunitest/suites/normal/procfs_children.cc` 覆盖：

- 活跃、僵尸与已回收子进程。
- 70 个子进程跨输出分片，单字节读取、回卷和跨越无匹配分片。
- 非组长线程 fork 及退出后的重新托管。
- `CLONE_PARENT` 和非组长 exec 保持父线程归属。
- 私有 PID namespace 内重新挂载 proc 后的 ID 转换。
- 命名 FIFO unlink 后，其 FD 链接保留原路径并附带 `(deleted)`。

测试已加入 dunitest whitelist，也可独立执行 `procfs_children_test`。
需要具备创建 PID/mount namespace 和挂载 proc 的权限；缺少能力按失败处理。

LMbench 的 `fifo_cleanup.sh` 使用该接口查找本次测试的 worker/writer，再核对
两条已删除 FIFO 的 FD 链接后终止 writer。runner 启用与脚本打包由测试套件维护。
这是保留原始 `lat_fifo` binary 时的外部生命周期适配；接口本身不含 LMbench 特例。
EOF 诊断之外的测量错误、非零退出、无有效结果或超时不能被转换成成功。
