# 本地 kind 启用 Gateway Redis 内容加密

本手册的示例目标为 `kind-hiroute-example` 的 `hiroute-system` namespace、`enterprise/main`
工作区及现有两副本 Direct Gateway Deployment。新集群按[企业 Kubernetes 启动手册](enterprise-kubernetes.zh-CN.md)
部署。切换复用 Gateway 的 `--redis-content-key-file`，为共享 AgentHistory 主记录和 prepared
记录启用 AES-256-GCM。Redis 密码、CA、管理端根密钥、会话 HMAC、账本及额度沿用原配置。

使用前按受信部署清单核对实际 context、namespace、workspace 和 Gateway Deployment。
工具按 Deployment／ReplicaSet 所有权发现动态 Pod，不要求卷或生产者登记配置。

## 先判断是否可以接续

Gateway 按配置读取一种格式。开启加密后，现有明文主记录无法导入，明文 prepared 或 delivered
候选也会失去接续能力。关闭加密后，AES-GCM 记录同样无法导入。加密记录绑定精确 Redis 地址，
涉及不同主记录、prepared 地址或密钥的替换均无法读取。Redis 健康与 Gateway Ready 只证明
连接或启动成功。历史可读性需要跨副本的业务验证。

本工具支持**无存量正文的切换**。仓库现有 Gateway 能读取和写入原生加密格式，但没有对
存量明文执行原位重写的运维接口。切换的前置评估覆盖所用 Redis DB 和整个配置前缀内的
AgentHistory 主记录及 prepared 记录，包含旧控制代。工具保留原记录、过期时间、索引和 gap
标记。它对 Redis 只执行认证、选库、角色检查、`SCAN` 与 `PTTL`，只报告计数和最长剩余
有效期，单位毫秒。评估期间正在写入的缓存可能变化，最终以围栏内的重新评估为准。

- `main` 或 `prepared` 大于零时，继续沿用当前模式，保持原客户端的接续能力。
  若当前是明文且历史仍需接续，暂停本次切换，保留原密钥配置。由历史所有者决定
  是否需要另行交付并验证能保留原地址、历史、交付证据和 TTL 的原位转换。
- 只有历史所有者确认现存历史已无接续需求，才可选择等待其按原 TTL 自然过期。
  等待可能造成旧客户端丧失原有的上下文或接续证据，由历史所有者确定能否接受。
  `no_expiry` 大于零或 `unexpected` 大于零时交由历史所有者核实，继续使用原模式。
- 启用前的最终评估要求 `main`、`prepared`、`unexpected` 均为零。已存在的 `gap`
  和索引仍保留。零计数只表示评估时该地址范围没有存量正文。工具无跳过此检查的参数。

## 固定目标、保管密钥并预览

先核对 Management 和两个 Gateway 的非 root 身份、完整配置确认及正常用量投递。
在本次窗口冻结镜像、权限与其他模板变更，保存 Deployment 和实际 Pod 的启动基线。

从可信执行主机运行，复用已授权的 kubeconfig、Redis 运维账户和私有 CA/密码文件。
账户需能读取实际 TLS 主库的 `ROLE`、目标 DB 的 `SCAN` 和 `PTTL`。根据旧 Gateway
仍在服务时的受信部署记录核对原 Redis URL、DB、前缀和工作区，保存原目标摘要。两台必须仍连接该目标。若指向新主库、DB、前缀，或旧目标的连续性证据缺失，暂停切换。
工具使用 URL 中的 TLS 主机名验证证书。需要端口转发时，由运维所有者核对实际转发路径
仍通往原主库及 DB，在预览、应用及回退间保持该绑定，并在每次重连后重新核对。

准备权限为 `0600` 的运维连接 JSON。填写实际非凭据 URL 和原前缀，密码和 CA
字段仅引用既有文件，密码文件同样保持私有。直连时删除 `connect_host` 和
`connect_port` 两个可选字段。端口转发时填该受信转发的监听地址和端口。

```json
{
  "endpoint": "rediss://redis.example.invalid:6379/0",
  "prefix": "replace-with-existing-prefix:",
  "username": "existing-operator",
  "password_file": "/private/operator/redis.password",
  "ca_file": "/private/operator/redis-ca.pem",
  "connect_host": "127.0.0.1",
  "connect_port": 16379
}
```

```sh
export KUBE_CONTEXT=kind-hiroute-example NS=hiroute-system WORKSPACE=enterprise/main
: "${REDIS_ACCESS:?填写私有运维连接 JSON 的路径}"
: "${LAUNCH_REVIEW:?填写已审阅的私有启动基线 JSON 路径}"
k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
rc() {
  python3 scripts/enterprise_kind_redis_content.py \
    --context "$KUBE_CONTEXT" --namespace "$NS" --workspace "$WORKSPACE" \
    --redis-access "$REDIS_ACCESS" --launch-review "$LAUNCH_REVIEW" "$@"
}
```

启动基线由部署所有者审阅并保存在私有文件中，在整个切换期间使用同一份内容。

- 从当前 Deployment 记录 `controller_uid` 和 `template_sha256`。
  摘要输入为 `.spec.template`，若 `.spec.template.spec.volumes` 为空则移除该字段。
  `target_sha256` 的输入是旧部署的 `[Redis URL, 前缀, 工作区]`。两个摘要都用
  `hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()`。
- 从经审阅的构建产物核对镜像引用、摘要、镜像配置的 `Entrypoint`、最终二进制路径和
  启动参数。将产物与两个节点上的实际 `containerStatuses[gateway].imageID` 绑定，
  原样记录这个带摘要的字段，包括运行时可能返回的 URI 前缀。使用本地标签时还需在替换前
  确认所有可能接管节点的缓存及拉取策略均指向同一已审阅产物。变更镜像后重新执行前置验收。
- 包装器场景保留模板的空缺 `command`，`entrypoint` 必须是
  `["/usr/local/bin/hiroute-local-launch"]`。基线中记录最终 `argv0` 的实际拼法和包装器额外
  前置或追加的 managed Tier 2 参数。若 Tier 2 参数已全部写在 Pod `args` 中，
  使用空 `tier2_args`。直接启动继续使用显式 `hirouted`，填实际的 `command` 作为
  `entrypoint`，`tier2_args` 填空数组。

```json
{
  "controller_uid": "REVIEWED_CONTROLLER_UID",
  "template_sha256": "REVIEWED_DEPLOYMENT_TEMPLATE_SHA256",
  "target_sha256": "REVIEWED_ORIGINAL_REDIS_TARGET_SHA256",
  "launch": {
    "image": "REVIEWED_GATEWAY_IMAGE_REFERENCE",
    "image_id": "REVIEWED_RUNTIME_IMAGE_ID_WITH_SHA256",
    "entrypoint": ["/usr/local/bin/hiroute-local-launch"],
    "executable": "/usr/local/bin/hirouted",
    "argv0": "/usr/local/bin/hirouted",
    "tier2_args": ["--tier2-content-directory", "/run/hiroute-content/spill",
                   "--tier2-timeout-ms", "5000", "--tier2-managed-content"]
  }
}
```

按实际部署填写以上值，文件权限使用 `0600`。脚本用 Pod 内的 `sh`、`readlink`、`awk`、
`id` 和 `sha256sum` 核对容器 PID 1 的可执行路径、运行 UID 和 NUL 分隔参数的摘要。
密钥和原始进程参数留在容器内。核对覆盖 Redis 参数、Pod 名称、UID、namespace、
ServiceAccount 和 managed Tier 2 参数。包装器须以 `exec` 启动 `hirouted` 并保留模板参数。
脚本支持参数中的字面值、所需 ConfigMap 值和 Pod 身份字段的 Downward API 引用。
遇到未预期的镜像入口、额外的参数变换、Pod 模板差异或缺少审阅证据时保留原模式。

```sh
rc preview
```

核对预览中的当前 Deployment、两个实际 Pod 与原 Redis 目标。由既有 Secret 管理渠道
准备同 namespace 的不可变 Secret `hiroute-redis-content-key`，唯一供 Gateway
挂载的条目是 `content.key`。
材料为独立随机的 32 字节密钥，用 64 个十六进制字符编码，可带一个末尾 LF 或 CRLF。
保管同一份密钥以供恢复。通过密钥文件导入，避免将其传入命令参数、环境变量、
配置图、日志或证据。若采用 kubectl，可由 Secret 所有者在目标名称尚不存在时执行：

```sh
: "${CONTENT_KEY_FILE:?填写受私有权限保护的现有密钥文件路径}"
k create secret generic hiroute-redis-content-key --from-file="content.key=$CONTENT_KEY_FILE"
k patch secret hiroute-redis-content-key --type=merge -p '{"immutable":true}'
```

Secret 已存在时，核对其来源、用途和不可变属性。保留原对象及原材料。工具只读取 Secret
的 UID 和不可变属性，模板挂载同一 Secret 的单个文件，投影权限使用 `0440`，由现有
非 root UID 和 Pod `fsGroup` 读取。工具拒绝不符合条件的模板，避免接管时临时提高权限。

## 在维护围栏内切换

由运维所有者暂停所有业务入口及直连写入，排尽请求、长流和 prepared 写入，并核对
Direct 用量队列已提交。持续阻止其他进程向同一 Redis 范围写历史，冻结部署自动化。
`--writers-fenced` 表示这些步骤已实际完成；Ready 或空扫描不能证明外部围栏。
Direct 用量只在内存保留，替换不能恢复未确认数据。

```sh
rc enable
: "${ENABLE_CONFIRM:?填写本次 enable 预览返回的 confirmation}"
rc enable --apply --writers-fenced --confirm "$ENABLE_CONFIRM"
k rollout status deployment/hiroute-gateway --timeout=5m
rc verify
rc complete
: "${COMPLETE_CONFIRM:?填写本次 complete 预览返回的 confirmation}"
rc complete --apply --writers-fenced --confirm "$COMPLETE_CONFIRM"
```

预览不变更部署。应用前重新扫描 Redis，绑定 Deployment UID、部署代、模板、当前 Pod／
进程和 Secret UID，并以对象 UID／resourceVersion 执行 CAS。`enable` 添加密钥参数、
Secret 投影和 pending 标记，Deployment 按自己的更新策略替换 Pod。整个滚动窗口
保持业务围栏，避免明文与加密写入混用。新 Pod 通过身份验证重新同步，无需额外登记。

`verify` 要求两个当前 Pod Ready、模式与模板一致，核对镜像、实际 PID 1、Redis 绑定、
不可变 Secret、非 root 读权限及 Redis 健康。变化或超时后重读预览，不重复使用旧 confirmation。
`complete` 要求零存量正文与围栏，仅把切换标为已确认。随后保持普通业务围栏，先做
受控 A→B 与反向接续，核对完整历史、prepared／delivered 证据、gap、PG 用量和可选
Tier 2。只保存脱敏计数和结论。将相同参数和挂载合入实际部署源后再恢复业务与自动化。

## 启用前回滚

仅 pending 且未写入加密正文时可回滚，预览与应用仍要求相同的 Redis 空扫描和全局围栏。

```sh
rc rollback
: "${ROLLBACK_CONFIRM:?填写本次 rollback 预览返回的 confirmation}"
rc rollback --apply --writers-fenced --confirm "$ROLLBACK_CONFIRM"
k rollout status deployment/hiroute-gateway --timeout=5m
rc verify
```

回滚撤下本次参数、投影和标记，保留 Secret 与原配置。等待两个动态 Pod 均以原模式
Ready 并验证通过后才恢复流量。结果不明时先运行 `rc preview`；不通过重新生成 Secret、
移除密钥、改前缀或清空 Redis 修复。已确认启用或发现活跃正文后自动降级关闭，保留
当前模板、原密钥和历史，由部署及历史所有者处理。Redis 自身持久化与备份沿用原策略。
