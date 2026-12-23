# HiRoute 集群验收工具使用指南

使用同一源码提交构建管理端和 Gateway 制品，再用
[验收入口](../scripts/enterprise_cluster_handoff.py)核对已取得的脱敏观察证据。
脚本只读本地 JSON 和仓库清单，写入新报告；现场探针、故障实验及真实请求由
获授权的执行者完成。验收采用 Direct 用量投递，不要求 Gateway 持久卷或生产者登记。

`observation` 对应交付环境，`real_upstream` 对应供应商实际请求，`controlled`
对应独立部署中的受控实验。三组分别报告缺项或矛盾。`handoff_evidence_matched`
只表示指定证据相符，不把[验收清单](../scripts/enterprise-acceptance-plan.json)的
其他项目自动改成通过。跨物理主机、PG／Redis 切换、TLS 轮换及容量测试需独立证据。

## 冻结与执行

1. 保留最终已提交候选的源码 SHA、功能与平台、两角色镜像 digest 和各自
   `hirouted` SHA-256。运行中实际二进制和镜像身份须与构建记录相符；两份同名程序
   分别核对。[容器镜像准备](enterprise-container-images.zh-CN.md)
2. 选定非全零的 32 位小写十六进制 `run_id` 和观测窗口，使用同步 UTC 时钟。
   窗口最长 24 小时，核验时距结束最多 24 小时。历史请求和旧构建保留原版本标记。
3. 以原始私有材料的安全摘录计算 `evidence_sha256`。关联标识采用本轮私有 HMAC
   归一化，同类字段跨来源保持一致。只提交数字、固定代码、摘要和脱敏标识，
   不包含密钥、令牌、正文、原始诊断或 SQL record。时间使用整数 Unix 毫秒。
4. 从候选仓库根目录执行；缺失字段可省略或置 null，保留待验结论。

```sh
python3 scripts/enterprise_cluster_handoff.py \
  --candidate "$FINAL_SHA" --run-id "$RUN_ID" \
  --evidence "$REDACTED_INPUT" --output "$NEW_REPORT"
```

返回码 0 表示指定证据匹配，1 表示拒绝、矛盾或写入失败，2 表示待验，3 表示夹具演示。
报告记录候选、输入与清单摘要，省略内部标识、金额和取证明细；输出必须为新私有文件。

## 现场证据与通过判据

| 检查 | 观察位置与判据 |
| --- | --- |
| 制品、双副本与同步 | A/B 使用不同的实际 Pod／进程。独立核对运行二进制、镜像、Pod UID、readiness、Redis healthy，以及 PG `gateway_sync_sessions` 当前进程已确认的 BundleVersion 和控制代。两次端口转发到同一 Pod 不算双副本。 |
| 请求与供应商次数 | 普通 Native Responses 目标，专用会话强制先到 A 再到 B。分别记录客户端 POST、SSE `response.completed`、status、令牌与时间窗。供应商完整审计覆盖迟到尝试及失败发送，用供应商 HTTP 请求 ID 关联 PG attempt；响应体 ID 与供应商 ID 不互相替代。 |
| 持久事实与账务 | 通过普通 CLI 分页核对 Plan、绑定、发布、会话、usage 和终态。独立 PG 快照核对相同 workspace／control epoch、request／event／producer／stream／sequence 的唯一终态及金额。每条请求的终态必须出现在原始 Direct 已封批次中，并由同次调用的管理端回执确认。readiness、空队列和 Tier 2 回执不证明计费完整。 |
| 价格 | 请求前后读取同一 Binding 的有效价格、代、币种和待生效状态；与冻结 quote、usage 及 PG 已提交金额一致。未知用量或价格保持缺项，不能补零。 |
| 强制 A→B 接续 | 使用共享历史 Plan，保存 A 完整前序和 B 实际规范化前缀的 HMAC／长度；B 诊断需关联第二请求及 `successful_prefix_reuse`、精确清理长度。只有相同会话或 Redis healthy 不足。 |
| 正式入口摘除 | 实际可选后端从 A+B 变为 B 后，经正式入口发送一条新 SSE。入口和两个后端计数以及供应商审计证明仅 B 接收且上游只收到一次；单 Pod 转发不足。 |
| Direct 丢响应重试 | 隔离环境中先确认 PG 提交，再受控丢弃响应。同一 Pod、同一进程保留原不可变批次重试，收到匹配回执；原事件／attempt／正金额保持单份，期间无新增上游 POST。重启后的新进程不能代替这项证明。 |
| 积压与退出 | 记录队列批次／字节、最老年龄、重试、拒绝、丢弃和最后 ACK 指标。覆盖有限窗口的正常排空与超时丢弃。Direct 的 32 MiB／4096 批次缓冲在崩溃或替换后不会恢复；未观察的尾部保持未知。 |

## 脱敏输入

当前输入 schema 为 `hiroute.enterprise-cluster-handoff-input/v1`。完整字段和相互关联
规则以[离线向量](../scripts/test-enterprise-cluster-handoff.py)及当前脚本为准。

- `observation.gateways.A/B` 的 `producer` 保存进程对应的 producer epoch 和 stream；
  不包含卷 claim 或登记凭证。运行记录仍需 Pod、process、镜像和可执行文件摘要。
- 为 `real_upstream.requests.first/next` 和 `real_upstream.ingress.request` 各提交
  `sealed_report` 和 `receipt`。`sealed_report.source=report_usage_batch_request` 对应实际发出的
  `ReportUsageBatchRequest`。保留其原始 `batch_id`、调用标识 `rpc_id`、Pod／进程、
  workspace／control epoch 及按原顺序投影的 `records`。workspace 取自批次成员的
  `bundle_version`，成员应属于同一 workspace 和控制代。每个成员提供
  `request_id`、`event_id`、`producer_epoch`、`stream` 和 `sequence`。其中请求终态的五个字段
  须与原请求及独立 PG 事实完全一致，执行事件 producer 须属于实际处理该请求的进程。
- `receipt.source=report_usage_batch_response` 对应同次实际调用收到的管理端
  `ReportUsageBatchResponse`。`state=committed`，使用
  `schema_version=hiroute.direct-usage-receipt/v1`，从响应本身摘取 `batch_id` 和 control epoch，
  从 `committed` 中选取对应 producer／stream 的 `through_sequence`。Pod／进程、workspace 和
  `rpc_id` 来自这次调用的观测上下文。`rpc_id` 与其他内部标识使用本轮 HMAC；
  请求和响应中的 `batch_id` 分别保留各自原始摘要。`response_matched=true` 仍需提供，
  验收以独立摘录的字段核对回执。水位只表示服务端看到的最高序号，允许中间缺号，
  终态是否在这批中由 `records` 证明。PG 与供应商证据分别提供。
- `controlled.kind=direct_ack_retry` 使用 `queued_record`、`sealed_report`、丢响应 `fault`、
  `pg_before/pg_after`、`receipt_before/receipt_after` 和 `retry_report`。故障只在与交付环境
  部署标识和 control epoch 均不同的隔离部署中注入。原发送和重试保持同 Pod／进程、
  同一原始批次 ID 及按序成员，并用各自的 `rpc_id` 关联尝试。`receipt_before` 记录原调用
  处于 `unacknowledged`，水位为 0；`receipt_after` 摘取重试调用实际收到的 committed 回执。
- 每项证据有自己的 `at_ms` 和 `evidence_sha256`。无法完整证明的否定条件保留空缺。

取证时分别为实际发出的请求和实际收到的响应保留各自的安全摘录，用不同的
`evidence_sha256` 引用。授权的隔离调试构建可使用
[共享管理通道的只读观测](../crates/gateway/src/server/remote/usage_metadata.rs)，按同一进程和
`rpc_id` 关联 `dispatched` 的 `request` 与 `response_received` 的 `response`。该观测仅在
Unix 调试构建启用 `e2e-test-control` 时可用。交付制品需取得该次实际调用的等价观测，
缺少原始已封批次或回复时保持待验。离线工具核对授权取证者提交的脱敏摘录，原始材料
由取证者私下保管和复核。

```sh
python3 scripts/test-enterprise-cluster-handoff.py
umask 077
DEMO_DIR="$(mktemp -d)"
python3 scripts/test-enterprise-cluster-handoff.py --demo > "$DEMO_DIR/input.json"
python3 scripts/enterprise_cluster_handoff.py \
  --candidate aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
  --run-id 00000000000000000000000000000000 \
  --evidence "$DEMO_DIR/input.json" --output "$DEMO_DIR/report.json"
```

夹具须返回 `fixture_only`／3，不作为真实验收。只有观察组证据时返回待验；签收采用
最终候选的新取证。独立的[正常业务 smoke](enterprise-deployment-acceptance.md)会发付费请求，
其 CLI 投影与本工具的独立 PG、供应商和故障证据各自保留。
