# 嵌套实体检索实验

后续版本在相同语料上调整了排序，SWE-QA20 与 Quarry20 的 Hybrid Entity Recall@10 分别提高到 44.28% 和 43.94%。[后续复测与消融](nested-member-support-experiment.md)

在相同基线上比较三种实现。main 固定为 `587240d377bc`。#461 使用同一基线应用 PR 的 `aeb3e373b8d0`。独立方案使用 `697b36cbb9ba`，包含源码投影索引和基于共同源码证据的实体去重。

如果目标是通用代码问答的 Top 10 召回，建议优先保留 main 或评估 #461。独立方案把输入字节减少近三分之一，并在精确归属样例中保住了内层方法，但两个基准的 Hybrid Entity Recall@10 都下降，SWE-QA20 尤其明显。

## 数据与评分

SWE-QA20 使用 11 个冻结仓库的 20 道原始问题，其中 17 道有可评分的诊断性 Entity Gold。Quarry20 使用 20 个冻结的代码变更前快照，20 道均可评分。每种实现均从源码重新建索引，使用本地 CPU 模型 `local/potion-code-16m-v2`。每题分别用 Hybrid、FTS、Vector 调用公开 MCP 接口 5 次，返回原生 Top 10 和完整实体预览。三种实现共 1,800 次有效调用。五次重复用于检查稳定性，均分后每题权重相同。

Entity Gold 采用同文件源码范围完整包含的诊断口径。一个外层类可以覆盖多个 Gold 范围。精确实体实验另按定义起始行识别唯一目标。两套分数回答的问题不同。

## 三组召回

| 数据集 | 路由 | main 实体 Hit@1 / Recall@10 | #461 实体 Hit@1 / Recall@10 | 独立方案实体 Hit@1 / Recall@10 | 文件 Recall@10（main / #461 / 独立） |
| --- | --- | ---: | ---: | ---: | ---: |
| SWE-QA20 | Hybrid | 35.29% / 52.65% | 35.29% / 53.63% | 35.29% / 33.01% | 63.82% / 65.29% / 60.10% |
| SWE-QA20 | FTS | 35.29% / 39.62% | 41.18% / 39.62% | 29.41% / 17.72% | 56.47% / 56.47% / 56.47% |
| SWE-QA20 | Vector | 29.41% / 38.31% | 29.41% / 39.29% | 35.29% / 29.13% | 63.14% / 64.61% / 61.37% |
| Quarry20 | Hybrid | 40.00% / 43.58% | 40.00% / 43.58% | 40.00% / 41.77% | 74.05% / 74.05% / 74.05% |
| Quarry20 | FTS | 30.00% / 20.54% | 30.00% / 20.54% | 25.00% / 21.83% | 59.05% / 59.05% / 62.38% |
| Quarry20 | Vector | 35.00% / 32.58% | 35.00% / 32.58% | 35.00% / 27.29% | 85.48% / 85.48% / 79.76% |

## Hybrid 候选、去重与排名

阶段计数按题去除重复观测后汇总。每个 Gold 范围权重为一，因而与上表的逐题宏平均略有不同。末列统计每题第 5 次调用 Top 10 内同文件中严格包含的结果对，保留独立证据的类和方法也会计为一对。

| 数据集 | 实现 | Gold 总数 | FTS 召回 | 向量召回 | 已加载 | RRF Top 10 | 最终 Top 10 | 嵌套结果对 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SWE-QA20 | main | 88 | 65 | 62 | 72 | 39 | 45 | 17 |
| SWE-QA20 | #461 | 88 | 65 | 62 | 72 | 39 | 46 | 0 |
| SWE-QA20 | 独立方案 | 88 | 64 | 64 | 72 | 34 | 28 | 6 |
| Quarry20 | main | 107 | 51 | 85 | 86 | 35 | 25 | 4 |
| Quarry20 | #461 | 107 | 51 | 85 | 86 | 35 | 25 | 0 |
| Quarry20 | 独立方案 | 107 | 47 | 84 | 84 | 32 | 23 | 4 |

SWE-QA20 上，独立方案逐题 Hybrid Entity Recall@10 高于 main 的有 2 题，持平 8 题，降低 7 题。独立去重步骤平均每次从 303.8 个候选中保留 299.1 个，再执行既有排序。

Quarry20 上，独立方案逐题 Hybrid Entity Recall@10 高于 main 的有 1 题，持平 17 题，降低 2 题。独立去重步骤平均每次从 310.8 个候选中保留 309.6 个，再执行既有排序。

`pylint:9` 展示了范围评分的影响。main 在第二名给出 `pylint/checkers/variables.py` 第 1200–3489 行，覆盖四个 Gold 范围。独立方案在第一名给出同文件第 2994–3017 行，这道题的 Entity Recall@10 从 100% 降到 20%。

SWE-QA20 的前期消融只启用新抽取，得到 Hybrid Entity Recall@10 33.01%。这次消融早于最终的 Rust 内部文档和短预览边界修正，单列作为判断投影影响的辅助证据。

## 索引成本

embedding 输入字节数根据实际发布的 fragment、元数据和本地模型预算重建，并逐条与存储的 FTS 输入核对。该列使用分词前的 UTF-8 字节。构建时间为各仓库或各快照建索引耗时之和，多个评测在同一台机器并行运行。

| 数据集 | 实现 | 实体 | fragment | embedding 输入字节 | 构建累计秒 |
| --- | --- | ---: | ---: | ---: | ---: |
| SWE-QA20 | main | 172,761 | 222,539 | 183,301,746 | 186 |
| SWE-QA20 | #461 | 172,761 | 222,539 | 183,301,746 | 162 |
| SWE-QA20 | 独立方案 | 174,681 | 199,394 | 125,875,795 | 396 |
| Quarry20 | main | 174,289 | 209,704 | 158,543,848 | 506 |
| Quarry20 | #461 | 174,289 | 209,704 | 158,543,848 | 495 |
| Quarry20 | 独立方案 | 174,627 | 189,727 | 108,819,066 | 330 |

SWE-QA20 相对 main 的 fragment 数变化为 -10.40%，embedding 输入字节变化为 -31.33%。

Quarry20 相对 main 的 fragment 数变化为 -9.53%，embedding 输入字节变化为 -31.36%。

六次串行构建另固定 Pylint 的同一提交和 2,233 个文件。按 main、#461、独立方案顺序运行一轮，再逆序运行一轮。两次从零构建的耗时分别为 main 6.02 / 6.12 秒、#461 6.00 / 6.17 秒、独立方案 5.71 / 5.80 秒。独立方案均值 5.75 秒，较 main 的 6.07 秒下降 5.2%。该计时仅覆盖这个仓库。

## 精确归属与预览

测试源码包含 `load`、局部类 `Decoder`、方法 `decode` 及局部函数 `normalize`。每个目标用独立标记查询。下表展示精确实体排名，三个路由在这组样例上得到相同结果。每类只有一道固定查询。

| 查询 | 期望实体 | main | #461 | 独立方案 |
| --- | --- | ---: | ---: | ---: |
| `archive_interface` | `Decoder` | 1 | 未进前十 | 1 |
| `unpack_wire_v3` | `Decoder::decode` | 1 | 未进前十 | 1 |
| `read_file` | `load` | 1 | 1 | 1 |

同时查询 `archive_interface unpack_wire_v3` 时，独立方案的 Hybrid 依次返回内层方法、类和局部函数，#461 只返回 `load`。自动化测试另覆盖 30 个短方法共享一个父 fragment、超预算分块、实际 FTS 和向量输入的实现归属、多行签名、CRLF、Unicode、非连续源码映射，以及文件变化后的恢复。旧版本索引沿用项目的显式 `zg --index --rebuild` 升级流程。

## 复现与原始证据

沿用两个套件现有的冻结 Gold 和评分版本。使用同一份候选包依次运行下列命令，`PKG` 指向打包输出，`RUN` 指向新的实验目录，`MODEL_CACHE` 指向固定的本地模型缓存，`REV` 是版本标识。

```sh
node benchmarks/zg-retrieval/run.mjs --package "$PKG" --output "$RUN/sweqa" \
  --corpus "$RUN/corpus" --model-cache "$MODEL_CACHE" --candidate-commit "$REV" --gold-stages
node benchmarks/zg-retrieval/expansion/run.mjs --suite quarry --package "$PKG" \
  --output "$RUN/quarry" --model-cache "$MODEL_CACHE" --candidate-commit "$REV" --gold-stages
```

原始证据在本机实验目录 `~/workspace/nested-retrieval-587240d/`。`comparison.json` 保存校验过的输入指纹、所有模式的指标、阶段覆盖与逐题 Hybrid 变化。`analysis/` 包含汇总、索引审计、精确实体探针和串行构建脚本。每个正式运行目录的 `report.json` 与 `gold-stages.json` 可与逐次原始响应交叉核对。

| 实现 | SWE-QA20 运行目录 | Quarry20 运行目录 | 原生二进制 SHA-256 前 16 位 |
| --- | --- | --- | --- |
| main | `base-sweqa` | `main-verified-quarry` | `06ba4ccda1cc9806` |
| #461 | `base461-sweqa` | `pr461-verified-quarry` | `c986053dab2aef04` |
| 独立方案 | `final-consolidated-sweqa` | `final-quarry` | `f129cd89e9dab64e` |

Quarry 首轮下载 Apache POI 超时，正式三组改从同一提交的本地 Git 快照重新检出并完整运行。SWE-QA20 最终组首次准备 Pylint 时检测到 Git 对符号链接的解释与基线不一致，在开始检索前退出。修正该临时检出的 Git 配置后单独重跑 Pylint，使用官方聚合器合并全部有效分片。三组的 11 个 SWE-QA 工作树内容哈希、模型文件哈希、原始问题和 Gold 均已核对。每种实现跨两套基准的二进制哈希一致。
