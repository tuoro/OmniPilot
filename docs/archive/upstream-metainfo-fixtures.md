> **Frozen reference（已归档）**：本文档记录媒体识别黄金夹具的历史来源与比对约定，仅作上游参考；当前实现见 [PR #5 Route A](../milestones/pr5-route-a.md)。

# 上游 MetaInfo 黄金样本夹具说明

## 1. 目的与上游快照

本文件说明 [metainfo_golden_cases.json](../../crates/omni-meta/tests/fixtures/metainfo_golden_cases.json) 的来源、字段语义、运行时 profile 引用、子集比对方式与排除项。

- 上游快照：`历史只读快照（未随仓库分发）`，MoviePilot v3，git HEAD `eba3840`，只读。
- 提取范围：媒体文件名/路径的元数据识别（`MetaInfo`、`MetaInfoPath`、`MetaInfoSnapshot`、`find_metainfo`、`MetaVideo`、`is_anime`、`ContentVariantMatcher`、`WordsMatcher`），以及 `_torrent_meta`、`_build_subtitle_meta`、`recognize` 端点入口中直接构造/断言 MetaInfo 的用例。
- 不拷贝上游 Python 实现；只保留结构化输入/预期数据。上游输入字符串原样保留（中文、空格、特殊字符、大小写、反斜杠均不规范化）。
- 顶层是 JSON 对象 `{ "runtime_profiles": { ... }, "cases": [ ... ] }`，共 **407** 条 case，`is_path=true` **71** 条，`is_path=false` **336** 条。

## 2. 扫描来源与条数

| 前缀 | 条数 | 上游来源 |
|---|---:|---|
| `titles` | 81 | `tests/fixtures/recognition/titles.py::meta_cases[0..80]`（由 `test_metainfo::test_metainfo` 执行） |
| `metainfo` | 74 | `tests/domain/recognition/test_metainfo.py` 全部内联/参数化用例中带明确预期字段的部分 |
| `anime` | 9 | `tests/domain/recognition/test_anime_source_metainfo.py` |
| `tags` | 83 | `tests/domain/recognition/test_metainfo_resource_tags.py` |
| `customwords` | 31 | `tests/domain/recognition/test_metainfo_custom_words.py`（title/torrent/subtitle/path × 7 变体 + 3 个专项用例） |
| `metavideo` | 9 | `tests/domain/recognition/test_metavideo_state.py` |
| `animecat` | 39 | `tests/domain/recognition/test_anime_category_titles.py` |
| `variant` | 41 | `tests/domain/recognition/test_content_variant.py`（含 MetaVideo/snapshot 的 Plus 与 `normalize_content_variant_key`） |
| `boundaries` | 5 | `tests/integration/recognition/test_recognition_rule_boundaries.py`（仅 MetaInfo/自定义词相关） |
| `endpoint` | 3 | `tests/api/media/test_media_recognize_endpoint.py` |
| `sourcesel` | 2 | `tests/chain/recognition/test_recognize_source_selection.py` |
| `tmdb` | 3 | `tests/modules/themoviedb/test_tmdb_recognize.py` |
| `download` | 2 | `tests/integration/download/test_download_media_source.py` |
| `history` | 2 | `tests/integration/download/test_download_history_episode_mapping.py` |
| `imdb` | 1 | `tests/modules/imdb/test_imdb_module.py` |
| `tmdbparity` | 8 | `tests/modules/themoviedb/test_tmdb_sync_async_parity.py`（中英紧贴标题回退） |
| `workflow` | 3 | `tests/workflow/runtime/test_workflow_actions.py`（2）+ `tests/integration/workflow/test_workflow_add_download.py`（1） |
| `transfer` | 6 | `tests/integration/transfer/test_content_variant_overwrite.py`（1）+ `tests/integration/transfer/test_transfer_execution_metadata.py`（5） |
| `rustaccel` | 1 | `tests/integration/acceleration/test_rust_accel.py`（唯一不重复的剧集组用例） |
| `subscription` | 4 | `tests/integration/subscription/test_subscribe_missing_scope.py`（2）+ `tests/integration/subscription/test_subscription_episode_numbering.py`（2） |

合计 **407** 条。每条 `source` 精确到文件与测试函数：

- 非参数化测试不带下标；同一非参数化函数内的循环/分支可以产生多条条目（共享同一 `source`），如 `test_emby_format_ids`、`test_metainfopath_movie_collection_parent_does_not_override_file_title`、`test_content_variant_custom_rules_and_invalid_regex_safety`、`test_real_episodes_and_numeric_dates_survive_crc32_filter`、`test_fetch_torrents_filters_special_season_zero`。
- 只有 `pytest.mark.parametrize` 用例与 `titles` 的 `meta_cases[i]` 才带后缀。参数化后缀采用 pytest 默认 id 或可读参数标签（如 `[True]`、`[sync]`、`[candidate_type=电视剧]`、`[paged=False]`、`[python]`）；`transfer` 使用完整默认 id `[filename-media_season-expected_season]`，以区分同一文件名的 `media_season=0/3`。`source` 用于定位上游测试函数与参数行；当 pytest 自动 id 对同一参数化行产生多个夹具条目（如部分 `[0]` 后缀）时，以唯一 `id` 作为夹具条目主键。
- `titles` 的 `source` 精确到 `tests/fixtures/recognition/titles.py::meta_cases[i]`。

## 3. 条目结构

以下为结构示意（顶层为 `{ "runtime_profiles": { ... }, "cases": [ ... ] }`；示例只展示一个 profile 和一条 case，`...` 省略列表中间项；夹具中 5 个 profile 与全部 407 条 case 均写全）：

```json
{
  "runtime_profiles": {
    "default_none": {
      "media_extensions": [".mp4", "..."],
      "audio_extensions": [".aac", "..."],
      "accelerator": "none",
      "api_media_extensions": [".mp4", "..."]
    }
  },
  "cases": [
    {
      "id": "customwords-0019",
      "input": {"title": "...", "subtitle": "..."},
      "is_path": false,
      "entry": "torrent",
      "options": {
        "global_custom_words": ["..."],
        "mtype": "电视剧",
        "runtime_profile": "default_none"
      },
      "expected": {"season_episode": "S04 E06", "apply_words": ["..."], "org_string": "..."},
      "source": "tests/domain/recognition/test_metainfo_custom_words.py::test_custom_words_fallback_matches_across_parsers[python-torrent-default-global]"
    }
  ]
}
```

顶层必填字段：`runtime_profiles`（profile 名 → `RuntimeConfig` 对象）与 `cases`（case 数组）。每条 case 必填 `id`、`input`、`is_path`、`expected`、`source`、`options`；其中 `options.runtime_profile` 必填，引用顶层 `runtime_profiles` 的键。可选 case 字段：`entry`（缺省 `metainfo`）、`forbidden_fields`、`forbidden_title_substrings`。所有 407 条 case 都通过 `options.runtime_profile` 引用一个 profile，不再内联运行时配置；5 个 profile 全部被至少一条 case 引用，无未使用 profile。

### 3.1 `entry` 与调用入口

| `entry` | 缺省 | 调用 | 输入/选项 | 预期语义 |
|---|---|---|---|---|
| 省略且 `is_path=false` | 是 | `MetaInfo(title, subtitle, custom_words, mtype=options.mtype)` | `input.title`、`input.subtitle`、`input.custom_words`、`options.mtype`、`options.global_custom_words` | `expected` 为 MetaInfo 字段子集 |
| 省略且 `is_path=true` | — | `MetaInfoPath(path, custom_words)` | `input.path`、`input.custom_words`、`options.global_custom_words` | `expected` 为 MetaInfoPath 字段子集 |
| `torrent` | — | `MetaInfo(title, subtitle, custom_words, mtype=options.mtype)`（上游 `_torrent_meta` 用 `TorrentInfo.title/description` 与 `MediaInfo(type=TV)`） | `input.title`、`input.subtitle`、`input.custom_words`、`options.mtype="电视剧"`、`options.global_custom_words` | MetaInfo 字段子集；`season_episode`、`apply_words`、`org_string` |
| `subtitle` | — | `MetaInfo(title, subtitle, custom_words or [])`（上游 `_build_subtitle_meta`） | `input.title`、`input.subtitle`、`input.custom_words`、`options.global_custom_words` | MetaInfo 字段子集；`season_episode`、`apply_words`、`org_string` |
| `snapshot` | — | `MetaInfoSnapshot.from_meta(meta)`；`options.isfile=true` 时 `meta=MetaVideo(title, isfile=true)`，否则 `meta=MetaInfo(title, subtitle, custom_words)`；若 `options.web_source` 存在，在快照前设置 `meta.web_source` | `input.title`、`options.isfile`、`options.web_source` | 快照字段子集（`kind`、`web_source`、`apply_words`、`content_variant` 等） |
| `endpoint` | — | `recognize` 端点：路径分支把反斜杠规范化为 `/`，若后缀在 `api_media_extensions` 中则构造 `MetaInfoPath` 后把 `title` 回写为原始标题；非路径分支构造 `MetaInfo(title, custom_words=options.custom_words)` | 路径：`input.path`（规范化）、`input.original_title`（原始）、`options.custom_words`；标题：`input.title`、`options.custom_words` | `expected` 为端点返回的 MetaInfo 字段子集；路径分支 `title` 为原始标题 |
| `find_metainfo` | — | `find_metainfo(title)` | `input.title` | `expected` 可含 `parsed_title` / `parsed_title_stripped`，其余为返回的 metainfo 字段 |
| `metavideo` | — | `MetaVideo(title, isfile=options.isfile or false)` | `input.title`、`options.isfile` | MetaVideo 字段子集 |
| `is_anime` | — | `is_anime(title)` | `input.title` | `expected.is_anime` 布尔值 |
| `content_variant` | — | `ContentVariantMatcher().match(title, rules=options.content_variant_rules)` | `input.title`、`options.content_variant_rules` | `expected.content_variant` |
| `words_matcher` | — | `WordsMatcher().prepare(title, custom_words)` | `input.title`、`input.custom_words`、`options.global_custom_words` | `expected.parsed_title`、`expected.apply_words` |

`find_metainfo` 的 `expected.parsed_title` 按上游断言精确比对；`parsed_title_stripped` 表示比对 `parsed_title.strip()`（上游只断言 `.strip()` 的两种情况）。`forbidden_title_substrings` 对 `find_metainfo` 返回的标题逐项做“不得包含”检查。`forbidden_fields` 对返回对象/字典逐项做“字段必须不存在”检查（如 `not hasattr(meta, "tmdbid")`、`"tmdbid" not in metainfo`）。

`content_variant_key` 不改变 `entry`：`variant-0039` 仍是默认 `MetaInfoPath` 条目，额外断言 `normalize_content_variant_key(path_meta.content_variant) == "pure"`。`variant-0040` 是 `metavideo` 的 `content_variant=="Plus"`，`variant-0041` 是 `snapshot`（`options.isfile=true`，即 MetaVideo 快照）的 `content_variant=="Plus"`。

### 3.2 `input`

- `title`：上游真实传入的标题/种子名/文件名。`subtitle` 仅在原测试传入时出现（可能是 `""`）。`path` 仅在 `is_path=true` 时出现，来自上游 `Path(...)` 的原始字符串（包括 Windows 路径字符串）。
- `original_title`：仅 `endpoint` 路径分支使用，保存端点收到的原始标题。`endpoint-0002` 的 `input.path` 是反斜杠规范化后的 `D:/武神主宰 (2020)/武神主宰.S01E680.mp4`，`input.original_title` 是上游原始字符串 `D:\武神主宰 (2020)\武神主宰.S01E680.mp4`；`expected.title` 是原始标题（含反斜杠）。`endpoint-0001` 的原始标题不含反斜杠，`original_title` 与 `path` 相同。
- `custom_words`：上游真实传入的识别词列表。**缺省表示上游传入 `None`**；`[]` 表示显式空列表（两者在 `@global`/全局回退语义上可能不同，见 `customwords-*`）。字符串中的 `\1` 等反斜杠在 JSON 中按标准转义为 `\\1`。`subtitle` 入口的包装函数会把 `None` 归一为 `[]`，但夹具仍保留上游入参：`customwords-0002`（subtitle default-global）缺省 `custom_words`，`customwords-0026`（subtitle empty-global）显式 `[]`。
- `titles` 组的标题输入统一带 `custom_words: ["#"]`，因为 `test_metainfo` 对所有非路径 `meta_cases` 都这样传参；`titles` 组的路径输入不带 `custom_words`。
- `endpoint-0003` 的上游入口是 `recognize(title="Some.Release.2024", custom_words="Some => Other")`（字符串）；端点会拆成列表后传给 MetaInfo，夹具记录归一后的 `options.custom_words: ["Some => Other"]`。

### 3.3 `options`

| 键 | 含义 |
|---|---|
| `runtime_profile` | **必填**，引用顶层 `runtime_profiles` 的 profile 名；回归器先解析 profile，再注入 recognition/API 运行时。5 个 profile 与字段语义见 §3.4。 |
| `global_custom_words` | 上游 `recognition_words` 夹具提供的全局识别词列表（`@global` 展开与缺省/空列表回退使用）；用于 `customwords-*` 的 title/torrent/subtitle/path 与 `words_matcher` 条目。 |
| `mtype` | 调用方已确定的媒体类型，取 `MediaType.value` 字符串（当前为 `"电视剧"`）；对应上游 `mtype=MediaType.TV`。用于 `download-0001`、`subscription-0003` 的 MetaInfo 入口和 7 条 `torrent` 入口。 |
| `isfile` | 仅 `entry=metavideo` 或 `snapshot` 使用；`metavideo` 缺省为 `false`，`snapshot` 仅在 MetaVideo 快照（`variant-0041`）时为 `true`，`metainfo-0008` 的 MetaInfo 快照不带此键。 |
| `content_variant_rules` | 仅 `entry=content_variant` 的自定义规则用例使用，对应上游注入的 `ContentVariantMatcher` 规则列表（`variant-0035..0037`）。 |
| `custom_words` | 仅 `endpoint-0003` 使用；端点字符串入参拆分后的列表。 |
| `media_season` | 仅 `transfer` 组中 `test_tv_episode_lookup_preserves_resolved_season` 的路径条目使用；显式记录参数行 `media_season`：`transfer-0002`/`0003`/`0005` 为 `null`，`transfer-0004` 为 `0`，`transfer-0006` 为 `3`。`null` 与“键缺失”在 typed schema 中可区分。 |
| `web_source` | 仅 `entry=snapshot` 使用；在 `MetaInfoSnapshot.from_meta` 之前对 MetaInfo 设置的手动值。`metainfo-0008` 为 `"Amazon"`，用于复现上游先设 `web_source`、快照、再改回 `Netflix` 的不可变快照断言。 |

### 3.4 顶层 `runtime_profiles` 与 `options.runtime_profile`

顶层 `runtime_profiles` 只定义实际用到的 5 个 profile；每个 profile 是一个完整的 `RuntimeConfig`，包含四个字段：

| 字段 | 含义 |
|---|---|
| `media_extensions` | 识别器用于判断“这是媒体文件”的扩展名列表（视频 + 字幕 + 歌词 + 音频）。 |
| `audio_extensions` | 识别器用于把音频文件路由到音乐分支的扩展名列表。 |
| `accelerator` | 有效加速路径：`"rust"`、`"none"` 或 `"fake"`，见下。 |
| `api_media_extensions` | API 运行时快照的媒体扩展名列表，仅端点路径判断使用；5 个 profile 全部为默认的 18 个 `RMT_MEDIAEXT`。 |

5 个 profile 的名称、配置与引用计数固定如下：

| profile 名 | `accelerator` | `media_extensions` | `audio_extensions` | `api_media_extensions` | case 引用数 |
|---|---|---|---:|---:|---:|
| `default_rust` | `rust` | 默认 61 项 | 默认 38 项 | 默认 18 项 | **169** |
| `default_none` | `none` | 默认 61 项 | 默认 38 项 | 默认 18 项 | **150** |
| `mkv_only` | `none` | `[".mkv"]`（1 项） | `[]`（0 项） | 默认 18 项 | **85** |
| `mkv_ass` | `none` | `[".mkv", ".ass"]`（2 项） | 默认 38 项 | 默认 18 项 | **2** |
| `default_fake` | `fake` | 默认 61 项 | 默认 38 项 | 默认 18 项 | **1** |

合计 **407** 条 case 全部通过 `options.runtime_profile` 引用上述 profile；5 个 profile 均被引用，没有死 profile。扩展名数组逐项沿用重构前内联配置的原值，未重排、未去重；完整列表见夹具顶层 `runtime_profiles` 或上游 `app/runtime/config.py`。

默认扩展名列表（顺序即 profile 中的顺序）：

- 视频（18，`api_media_extensions` 默认值）：`.mp4`、`.mkv`、`.ts`、`.iso`、`.rmvb`、`.avi`、`.mov`、`.mpeg`、`.mpg`、`.wmv`、`.3gp`、`.asf`、`.m4v`、`.flv`、`.m2ts`、`.strm`、`.tp`、`.f4v`
- 字幕（4）：`.srt`、`.ass`、`.ssa`、`.sup`
- 歌词（1）：`.lrc`
- 音频（38，`audio_extensions` 默认值）：`.aac`、`.ac3`、`.amr`、`.caf`、`.cda`、`.dsf`、`.dff`、`.kar`、`.m4a`、`.mp1`、`.mp2`、`.mp3`、`.mid`、`.mod`、`.mka`、`.mpc`、`.nsf`、`.ogg`、`.pcm`、`.rmi`、`.s3m`、`.snd`、`.spx`、`.tak`、`.tta`、`.vqf`、`.wav`、`.wma`、`.aifc`、`.aiff`、`.alac`、`.adif`、`.adts`、`.ape`、`.flac`、`.midi`、`.opus`、`.sfalc`
- 默认 `media_extensions`（61）= 视频 + 字幕 + 歌词 + 音频；`default_rust`/`default_none`/`default_fake` 的 `media_extensions` 为该 61 项，`mkv_only` 为 `[".mkv"]`，`mkv_ass` 为 `[".mkv", ".ass"]`；`default_rust`/`default_none`/`mkv_ass`/`default_fake` 的 `audio_extensions` 为该 38 项，`mkv_only` 为 `[]`；所有 profile 的 `api_media_extensions` 为该 18 项。

**测试实际默认值的来源**：上游 `app/domain/meta/runtime.py` 的模块级默认是空 provider/`None`，但 `tests/conftest.py` 在导入时调用 `prepare_backend()`；`app/testing/bootstrap.py` 会调用 `configure_domain_dependencies()`，再经 `configure_recognition_runtime` 注入测试 settings 的默认值：

- `media_extensions` = `RMT_MEDIAEXT`（18 个视频扩展）+ `RMT_SUBEXT`（4 个字幕扩展）+ `RMT_LYRICSEXT`（1 个歌词扩展）+ `RMT_AUDIOEXT`（38 个音频扩展）= **61** 项；
- `audio_extensions` = `RMT_AUDIOEXT` = **38** 项；
- `accelerator` = `rust_accelerator` 模块（`RUST_ACCEL` 默认开启；扩展不可用时内部回退 Python，预期结果一致）；
- API 运行时由 `tests/conftest.py` 的 `build_api_runtime_config(settings)` 提供，`media_extensions` = `RMT_MEDIAEXT` = **18** 项。

因此夹具记录的是**测试实际生效的运行时**，不是 `runtime.py` 模块级空默认。音频路由用例 `metainfo-0029..0031` 依赖非空的 `audio_extensions`，若按空默认执行会把音频误当视频。完整扩展列表见夹具顶层 `runtime_profiles` 或上游 `app/runtime/config.py`。

`accelerator` 取值与分布：

- `"rust"`（169 条，引用 `default_rust`）：上游 bootstrap 默认 Rust 加速路径，测试未强制 Python 回退，且该入口实际使用加速器。包括 `titles`、默认 `metainfo` 路径/标题、`endpoint`、`transfer`、`anime-0001..0005` 等。
- `"none"`（237 条，引用 `default_none` 150 + `mkv_only` 85 + `mkv_ass` 2）：测试显式 `accelerator=None`、monkeypatch Rust 解析函数为 `None`/抛错以强制 Python 回退，或该入口不查询加速器（`metavideo`/`is_anime`/`content_variant`/`words_matcher`，以及由 MetaVideo 构造的 snapshot）。`torrent`/`subtitle` 入口会构造 `MetaInfo` 并查询加速器；记 `none` 是因为上游 custom-words 测试的 Python 分支 monkeypatch 了 `get_metainfo_accelerator`（`test_metainfo_custom_words.py:89`）。
- `"fake"`（1 条，引用 `default_fake`）：`customwords-0016` 注入 `SimpleNamespace(parse_metainfo=Mock(side_effect=AssertionError), supports_extended_media_ids=lambda: True)`，用于断言含圆括号 TMDB 标签的全局规则必须走 Python 解析器。

逐例覆盖的显式运行时修改（case 通过 `options.runtime_profile` 引用对应 profile）：

| 条目 | profile | `media_extensions` | `audio_extensions` | `accelerator` | 依据 |
|---|---|---|---|---|---|
| `metainfo-0009`、`metainfo-0010` | `mkv_only` | `[".mkv"]` | `[]` | `none` | 上游 `configure_recognition_runtime(media_extensions_provider=lambda: (".mkv",), audio_extensions_provider=lambda: (), accelerator=None)`。 |
| `metainfo-0014`、`metainfo-0015` | `mkv_ass` | `[".mkv", ".ass"]` | 默认 38 项 | `none` | 上游 monkeypatch `metainfo_module.get_media_extensions` 为 `(".mkv", ".ass")`，并 patch Rust `parse_metainfo`/`parse_metainfo_path` 返回 `None`。 |
| `tags-*` | `mkv_only` | `[".mkv"]` | `[]` | `none` | `recognition_backend` fixture 的 Python canonical 分支（`_media_extensions_provider=lambda: (".mkv",)`、`_audio_extensions_provider=lambda: ()`、`_metainfo_accelerator=None`）；Rust 分支预期相同，只保留一份。 |
| `customwords-*` | `default_none`（`customwords-0016` 为 `default_fake`） | 默认 61 项 | 默认 38 项 | `none` / `fake` | `test_custom_words_fallback_matches_across_parsers` 与 `test_global_custom_words_preserve...` 的 Python canonical 分支；`customwords-0016` 注入 fake accelerator。 |
| `animecat-*` | `default_none` | 默认 61 项 | 默认 38 项 | `none` | 每个测试 patch `app.adapters.system.rust.parse_metainfo` 返回 `None`。 |
| `anime-0006`、`anime-0007..0009` | `default_none` | 默认 61 项 | 默认 38 项 | `none` | `anime-0006` patch `supports_extended_media_ids=False` 且 `find_metainfo` 抛错；`anime-0007..0009` patch `find_metainfo` 返回 `None`。 |
| `boundaries-0001` | `default_none` | 默认 61 项 | 默认 38 项 | `none` | 上游 monkeypatch `get_metainfo_accelerator=lambda: None`；`boundaries-0002..0005` 是 `words_matcher` 入口，不查询加速器，同样引用 `default_none`。 |
| `variant-0041`（MetaVideo snapshot） | `default_none` | 默认 61 项 | 默认 38 项 | `none` | MetaVideo 不查询加速器；`variant-0038/0039` 的 MetaInfo/MetaInfoPath 与 `metainfo-0008` 的 MetaInfo snapshot 使用 `default_rust`。 |

其余未列出条目引用 `default_rust`（`titles`、默认 `metainfo`、`endpoint`、`transfer`、`anime-0001..0005`、`metainfo-0008`、`variant-0038/0039` 等）。`metavideo`/`is_anime`/`content_variant`/`words_matcher`/`torrent`/`subtitle` 等入口按上游测试的 Python canonical/强制回退语义引用 `default_none`，而不是因为它们单独改变了扩展名列表。

统计：407/407 条 case 全部引用 profile；5 个 profile 均被引用/无死 profile；profile 引用计数为 `default_rust` 169、`default_none` 150、`mkv_only` 85、`mkv_ass` 2、`default_fake` 1；按 case 汇总的 `accelerator` 分布为 `rust` 169、`none` 237、`fake` 1；`media_extensions` 为默认 61 项的 320 条、仅 `.mkv` 的 85 条、`.mkv`+`.ass` 的 2 条；`audio_extensions` 为默认 38 项的 322 条、空列表的 85 条；`api_media_extensions` 全部为 18 项默认列表。

## 4. `expected` 字段词汇与语义

`expected` 以子集形式收录上游测试直接断言的字段，不是完整对象快照；少数条目还包含与上游行为一致、但上游未直接断言的补充期望（见 §4.4）。比对时按“子集 + 约束”执行：只检查 `expected` 中出现的键；未出现的字段不作要求。`expected` 中的显式 `null` 与“键缺失”不同：前者断言字段为空/`None`，后者表示不检查。

### 4.1 精确值字段

| 字段 | 说明 |
|---|---|
| `type` | 媒体类型字符串：`"未知"`、`"电视剧"`、`"电影"`、`"音乐"` 等（上游 `MediaType.value`）。 |
| `cn_name`、`en_name`、`name`、`original_name` | 中文名、英文名、综合名、应用识别词前的原始名。`original_name` 可能为 `null`。 |
| `year` | 年份字符串或 `null`（上游部分用例把空年份归一为 `null`）。 |
| `part` | 分段/部数（`titles` 组，通常为 `""`）。 |
| `season`、`episode` | **显示字符串形态**：`titles` 组为 `"S01"` / `"E01"`；内联用例的 `meta.episode` 断言同样是 `"E04"` 等。保持上游断言形态，不转换。 |
| `begin_season`、`end_season`、`begin_episode`、`end_episode` | 整数或 `null`（内联断言的原生字段）。 |
| `season_list`、`episode_list` | 整数列表（如 `[1,2,3]`、`[2,3,4,5,6,7]`）。 |
| `total_episode` | 整数；部分用例断言 `0`。 |
| `season_episode` | 显示字符串，如 `"S04 E06"`（`customwords-*`）。 |
| `restype` | 上游 `edition`（资源类型 + 资源效果，不含分辨率）；`titles` 组 target 的键名就是 `restype`。 |
| `resource_type` | 上游基础资源类型（不含资源效果/分辨率），如 `"WEB-DL"`、`"UHD BluRay REMUX"`；与 `restype` 区分。 |
| `pix` | 上游 `resource_pix`（分辨率字符串，保持上游断言值，如 `"2160p"`、`"1080i"`；`tags` 组按上游断言取 `.lower()` 后的值）。 |
| `video_codec` | 上游 `video_encode`（如 `"H265"`、`"x265 10bit"`、`"AV1"`）。 |
| `video_bit` | 位深，如 `"10bit"`。 |
| `audio_codec` | 上游 `audio_encode`（如 `"AAC"`、`"DDP 5.1"`、`"DTS-HD MA 5.1"`）。 |
| `fps` | 整数或 `null`；`titles` 组中 target 没有 `fps` 键的条目不包含此字段。 |
| `resource_effect` | 资源效果，如 `"HDR"`、`"HDRVivid"`。 |
| `web_source` | 流媒体平台来源，如 `"Amazon"`；断言 `null` 时表示空。`metainfo-0008` 的 snapshot 断言 `"Amazon"`，`metainfo-0009`/`metavideo-0001` 等断言 `"Amazon"`，`metavideo-0002` 断言 `null`。 |
| `resource_team` | 发布组/字幕组字符串。 |
| `media_source`、`media_id` | 统一媒体来源字符串（`"themoviedb"`、`"bangumi"`、`"anilist"`）与 ID 字符串；`null` 表示断言为空。 |
| `episode_group` | 剧集组 ID 字符串或 `null`。 |
| `apply_words` | 实际生效的识别词列表（顺序按上游断言）；可用于 MetaInfo/torrent/subtitle/snapshot/words_matcher/endpoint 等入口。 |
| `org_string` | 应用识别词后的原始字符串（`MetaInfo`/`MetaInfoPath` 的 `org_string`）。 |
| `title` | 音乐路由用例的 `MetaMusic.title`（曲名），或 `endpoint` 路径分支回写后的原始标题；与普通 MetaInfo 的 `title` 语义不同，按条目上下文解释。 |
| `subtitle` | 仅 `customwords-*`：应用识别词后的副标题。 |
| `artists` | 仅音乐路由用例：歌手列表。 |
| `audio_format` | 仅音乐路由用例：`"FLAC"` / `"APE"`。 |
| `content_variant` | 内容变体字符串（`"Plus"`、`"Pure"`、`"Extra"`、`"House"` 等）或 `""`。 |
| `content_variant_key` | 仅 `variant-0039`：`normalize_content_variant_key(content_variant)` 的结果（`"pure"`）。这是上游直接断言，不是派生展示字段。 |
| `kind` | `MetaInfoSnapshot.kind`，仅 `entry=snapshot`；当前仅 `"video"`。 |
| `is_anime` | 布尔值（`entry=is_anime`）。 |
| `parsed_title` | `find_metainfo` 或 `words_matcher` 返回/处理后的标题（精确值）。 |
| `parsed_title_stripped` | `find_metainfo` 返回标题经 `.strip()` 后的值（仅 `find_metainfo`）。 |

### 4.2 约束字段（非精确值）

这些键保留上游“子串/前缀/非空/不等”断言，不虚构完整值：

| 键 | 语义 |
|---|---|
| `cn_name_contains` | `cn_name` 包含给定子串。 |
| `cn_name_not_contains` | `cn_name` 不存在或为空，或不包含给定子串（对应上游 `if meta.cn_name: assert ... not in ...`）。 |
| `cn_name_nonempty` | `cn_name` 为真值（非空）。 |
| `cn_name_not_equals` | `cn_name` 不等于给定值（字段缺失/为空也满足）。 |
| `name_nonempty` | `false` 表示 `name` 为假值（空/缺失）；`true` 表示非空。 |
| `restype_startswith` | `restype`（上游 `edition`）以给定字符串开头。 |
| `resource_term_contains` | 上游派生属性 `resource_term` 包含给定字符串。 |

### 4.3 与上游属性名的对应

| 夹具键 | 上游属性 |
|---|---|
| `restype` | `meta.edition`（`titles` target 键名即 `restype`） |
| `pix` | `meta.resource_pix` |
| `video_codec` | `meta.video_encode` |
| `audio_codec` | `meta.audio_encode` |
| `season` / `episode` | `meta.season` / `meta.episode`（显示字符串） |
| `begin_season` 等 | `meta.begin_season` 等（整数/`null`） |
| `content_variant_key` | `normalize_content_variant_key(meta.content_variant)`（仅 `variant-0039` 断言） |

`season`/`episode` 与 `begin_season`/`begin_episode` 同时存在时，分别按各自形态比对；不要把 `"S01"` 转成 `1`，也不要把 `1` 转成 `"S01"`。

### 4.4 补充期望（非上游直接断言）

绝大多数 `expected` 键来自上游测试的直接断言；下列条目保留了与上游行为一致、但上游测试未直接断言的补充期望。这些值不是错抄，也不改变条目数或 id；回归器可将它们作为额外契约检查，或按“仅直接断言”模式跳过并在报告中注明。

| 条目 | 补充键/值 | 上游直接断言 | 依据 |
|---|---|---|---|
| `transfer-0002`、`transfer-0003` | `begin_season`: 2 / 0 | `task.meta.begin_episode == 4`；`tmdb_episodes(season=expected_season)` | 这两行的 `media_season=None`，`expected_season` 分别为 2/0；文件名季号 2/0 是由季号解析断言间接推出，并非直接 `assert meta.begin_season`。 |
| `transfer-0004`、`transfer-0006` | `begin_season`: 2 | 同上 | 这两行分别是同一文件名 `Test.Show.S02E04.mp4` 的 `media_season=0` / `media_season=3` 参数行，`expected_season` 分别为 0/3，来自媒体季覆盖；上游没有断言文件名 `S02` 对应的 `meta.begin_season`。`begin_season: 2` 是与文件名解析行为一致的补充期望；`begin_episode: 4` 是直接断言。`options.media_season` 本身是上游参数行，不是补充断言。 |
| `boundaries-0002..0004` | `apply_words`: `["E <> $ >> EP+1"]` | `prepared == expected`（`WordsMatcher().prepare()` 的第二返回值被丢弃） | 规则确实生效才会得到 `prepared`；`apply_words` 是对生效规则列表的补充期望。 |
| `workflow-0002` | `begin_season`: 1 | `[item.meta_info.begin_season for item in result.torrents] == [0]` | 输入包含 `Test S00` 与 `Test S01`，筛选后只剩 `begin_season == 0` 的候选；`Test S01` 的 `begin_season: 1` 是由过滤结果推出的补充期望。 |
| `anime-0006` | `forbidden_title_substrings`: `["anilistid=", "anilist="]` | `metainfo["media_source"] == "anilist"`、`metainfo["media_id"] == "154587"` | 上游该测试未断言标题清理；负向约束依据 `find_metainfo` 的扩展来源 ID 清理语义（同文件 `anime-0001..0003` 等）补充。 |
| `rustaccel-0001` | `media_source`: `"themoviedb"`、`media_id`: `"46195"` | `result["tmdbid"] == 46195`、`type`、`episode_group`、`begin_season` | 上游只断言 Rust 解析结果字典的 `tmdbid` 等键；`media_source`/`media_id` 是 `MetaInfo` 对显式来源标签的等价字段映射。 |
| `sourcesel-0001` | `type`: `"电视剧"` | `result.tmdb_id == 120089`、`captured["media_source"] == MediaSource.TMDB`、`captured["media_id"] is None`、`captured["mtype"] == MediaType.TV` | `type` 由上游断言的 `mtype == MediaType.TV` 映射为中文枚举值，不是直接断言 `MetaInfo.type`。 |
| `sourcesel-0002` | `media_source`: `"themoviedb"`、`media_id`: `"23155"` | `result is not None`、`captured["media_source"] == MediaSource.TMDB`、`captured["media_id"] == "23155"` | 上游断言的是传给下游的 captured 入参，不是 `MetaInfo` 字段；夹具映射为 `MediaInfo`/`MetaInfo` 字段的补充期望。 |

说明：`transfer-0005` 的 `begin_episode: 4`、`boundaries-0005` 的 `apply_words`、`workflow-0001` 的 `begin_season: 0` 均有上游直接断言（或包含在直接断言的筛选结果中），不属于补充期望。`endpoint-0001`/`endpoint-0002` 的 `expected.title` 是上游直接断言 `assert metainfo.title == title`；`metainfo-0008` 的 `expected.web_source`、`variant-0039` 的 `content_variant_key`、`variant-0040`/`0041` 的 `content_variant` 也都是上游直接断言。`rustaccel-0001` 与 `sourcesel-0001/0002` 的补充键属于上游断言到 `MetaInfo` 字段的等价映射，见上表。

## 5. 子集比对语义

1. 默认 `MetaInfo`/`MetaInfoPath`（`entry` 省略）：先把 `options.runtime_profile` 解析到顶层 `runtime_profiles` 中的 profile，再按该 profile 配置识别运行时，然后对 `expected` 的每个键按 §4.1/§4.2 检查返回对象的对应属性；`forbidden_fields` 检查属性不存在。未列出的字段不参与比较。上游断言中的元组（如 `apply_words == ()`）在 JSON 中用数组表示。
2. `torrent`：按 `MetaInfo(title, subtitle, custom_words, mtype=options.mtype)` 构造；`options.mtype` 为 `"电视剧"`；`options.global_custom_words` 提供全局识别词；`expected` 键按 MetaInfo 属性检查。
3. `subtitle`：按 `MetaInfo(title, subtitle, custom_words or [])` 构造；入参 `custom_words` 缺省（`None`）与 `[]` 都归一为 `[]`，但 `input.custom_words` 保留上游原始入参形态；`expected` 键按 MetaInfo 属性检查。
4. `snapshot`：若 `options.isfile=true` 则构造 `MetaVideo(title, isfile=true)`，否则构造 `MetaInfo(title, subtitle, custom_words)`；若 `options.web_source` 存在，先设置 `meta.web_source`，再取 `MetaInfoSnapshot.from_meta(meta)`；`expected` 键按快照属性检查（`kind`、`web_source`、`apply_words`、`content_variant` 等）。
5. `endpoint`：路径分支先按解析后的 profile 的 `api_media_extensions` 判断路径后缀，并把反斜杠规范化为 `/` 构造 `MetaInfoPath`，随后把 `title` 回写为 `input.original_title`；非路径分支构造 `MetaInfo(title, custom_words=options.custom_words)`。`expected` 键按端点返回对象检查；路径分支的 `expected.title` 必须等于原始标题。
6. `find_metainfo`：返回 `(parsed_title, metainfo_dict)`；`parsed_title`/`parsed_title_stripped` 比对标题，`forbidden_title_substrings` 检查标题，其余 `expected` 键查 `metainfo_dict`，`forbidden_fields` 检查字典键不存在。
7. `metavideo`：直接调用 `MetaVideo(title, isfile=options.isfile or false)`；`expected` 键按 §4.1/§4.2 查 MetaVideo 属性。
8. `is_anime`：返回布尔值，与 `expected.is_anime` 比较。
9. `content_variant`：返回变体字符串，与 `expected.content_variant` 比较；`options.content_variant_rules` 存在时作为自定义规则传入。
10. `words_matcher`：返回 `(parsed_title, apply_words)`，分别与 `expected.parsed_title`、`expected.apply_words` 比较；`options.global_custom_words` 作为全局规则来源。
11. `content_variant_key`：在 `expected` 出现时，对相应对象的 `content_variant` 调用 `normalize_content_variant_key` 后比较；当前仅 `variant-0039`（默认 `MetaInfoPath` 条目）使用。
12. 字符串比较区分大小写与空白；不做 Unicode 归一化、不去首尾空白（除非键名明确为 `*_stripped`）。
13. `null` 表示该字段为空/为 `None`；`[]`/`{}` 表示空集合。`expected` 中缺失的键不参与比较。
14. `options.runtime_profile` 是每条 case 的必填引用；回归器必须先按顶层 `runtime_profiles` 解析出完整 `RuntimeConfig`，再在调用识别入口前应用 `media_extensions`、`audio_extensions`、`accelerator`，并在 `endpoint` 路径判断前应用 `api_media_extensions`。未知或缺失 profile 不得静默回退默认配置；忽略这些配置会导致音频路由、文件后缀判断和端点路径分支结果不符。
15. §4.4 列出的补充期望按同样规则检查；它们不是上游直接断言，回归器可选择跳过并在测试报告中注明。

## 6. 去重与计数记录

最终 **407** 条。相对上一版 390 条，新增/恢复 **17** 条，且没有删除条目：

1. `customwords` +14 → **31**：
   - 恢复 `title-empty-global` 1 条（`customwords-0018`）；
   - 恢复 7 个 `torrent` 变体（`customwords-0019..0025`）；
   - 恢复 6 个缺失的 `subtitle` 变体（`customwords-0026..0031`）；`subtitle-default-global` 是原有的 `customwords-0002`，本次修正其 `entry`/入参，不新增条目。
2. `transfer` +1 → **6**：`test_tv_episode_lookup_preserves_resolved_season` 的 `Test.Show.S02E04.mp4` 有 `media_season=0` 与 `media_season=3` 两行；保留为 `transfer-0004`（`media_season=0`）和新增 `transfer-0006`（`media_season=3`）。`transfer-0002/0003/0005` 的 `media_season` 为显式 `null`。
3. `variant` +2 → **41**：新增 `variant-0040`（`MetaVideo` 的 `content_variant=="Plus"`）与 `variant-0041`（MetaVideo snapshot 的 `content_variant=="Plus"`）；原有 `variant-0039` 增加 `expected.content_variant_key=="pure"`。
4. 其余前缀条数不变：`titles` 81、`metainfo` 74、`anime` 9、`tags` 83、`metavideo` 9、`animecat` 39、`boundaries` 5、`endpoint` 3、`sourcesel` 2、`tmdb` 3、`download` 2、`history` 2、`imdb` 1、`tmdbparity` 8、`workflow` 3、`rustaccel` 1、`subscription` 4。

去重键由 **五元组** `(entry, input, is_path, options, expected)` 与由 `options.runtime_profile` 解析出的 `RuntimeConfig` 共同组成，并同时纳入 `forbidden_fields`、`forbidden_title_substrings` 负向约束。五元组重复数为 **0**，且解析后的 `RuntimeConfig` 也进入 typed `CaseKey` 判重。按 `(input, is_path, expected)` 的旧三元组不再作为去重键：恢复 `entry` 维度后，`title`/`torrent`/`subtitle` 以及 `transfer` 的 `media_season=0/3`、MetaVideo/snapshot 等条目会有意共享同一三元组，当前共有 9 组三元组同形，均由 `entry`/`options` 区分，不是重复条目。

其他已核对的合并规则：

- `test_custom_words_fallback_matches_across_parsers` 的 `rust` 后端与 `python` 后端同输入同预期，只保留 `python` canonical 行；`title`/`torrent`/`subtitle`/`path` 四个入口均保留。
- `tmdbparity` 按唯一标题去重（同一标题的不同 `use_async` 行只保留一份）。
- `subtitle period` 按 `(title, subtitle)` 去重（同一输入的不同 `use_rust` 行只保留一份）。
- `transfer` 的 `media_season` 参数行不去重：`media_season=0` 与 `3` 是不同参数轴，必须分别保留。
- `endpoint` 的两条路径参数（POSIX 与 Windows 原始路径）都保留；`endpoint-0002` 同时记录规范化的 `input.path` 与原始 `input.original_title`。

## 7. 排除项与理由

以下上游测试/文件被检查但未逐条收录；理由分三类：弱断言、非 MetaInfo 字段、纯 mock/行为/缓存/序列化。

### 7.1 `tests/domain/recognition/test_metainfo.py`

- `test_metainfopath_without_custom_words`、`test_metainfopath_with_empty_custom_words`：只断言对象非空，没有可断言的识别字段。
- `test_set_episode_updates_total_when_replacing_range_with_single`：断言 `set_episode` 模型 setter 行为，不是文件名识别。
- `test_custom_words_apply_words_recording`：`if meta.apply_words:` 条件弱断言；同类强断言已由 `metainfo-0044` 等覆盖。
- `test_torrent_title_match_ignores_question_mark_variants`、`test_torrent_title_match_rejects_season_absent_from_target_series`、`test_torrent_subtitle_match_ignores_truncated_tail`：`TorrentHelper` 匹配行为，无 MetaInfo 字段预期。
- `test_tokens_prev_and_cur_bracket_the_consumed_token`：`Tokens` 内部词元状态，不是公开识别结果。
- `test_metainfo_keeps_video_path_for_non_audio_files`：只断言 `not isinstance(meta, MetaMusic)`，为纯否定类型断言。
- `test_python_metainfo_preserves_all_resource_types`：与默认入口 `test_metainfo_preserves_all_resource_types` 同输入同预期，只保留后者。
- `test_subtitle_episode_range_fin_with_default_parser`：与 `test_python_subtitle_episode_range_fin_with_chinese_season` 同输入同预期，只保留后者。
- `test_metainfo_music_round_trip_preserves_fields`：序列化/反序列化 round-trip，不是识别字段。
- `test_get_torrent_episodes_applies_custom_words`：`TorrentHelper.get_torrent_episodes` 文件集数映射，不是 MetaInfo 字段。
- `test_anime_parser_preserves_numeric_special_season_zero`、`test_anime_parser_ignores_empty_and_invalid_season_values`：mock `anitopy.parse` 返回字典后直接构造 `MetaAnime`，不是真实文件名输入。
- `test_metainfo`：`meta_cases` 已全部以 `titles-*` 收录，不重复建条目。

### 7.2 `tests/domain/recognition/test_metainfo_custom_words.py`

- `test_empty_custom_words_without_global_rules`：断言 `resolve_custom_words` 与 `_rust_parse_options` 内部结果，不是 MetaInfo 字段。
- `test_should_reparse_torrent_meta_avoids_redundant_global_only_reparse`：订阅缓存重算决策，不是识别结果。
- `test_words_matcher_large_ruleset_caches_compiled_bundle_without_thrashing`：大规则集缓存/性能行为。
- `test_custom_words_fallback_matches_across_parsers` 的 `rust` 后端 28 行：与 `python` 后端同输入同预期，只保留 `python` canonical 行；`title`/`torrent`/`subtitle`/`path` 四个入口的 7 个变体均已保留（28 条）。
- `test_global_custom_words_preserve_resolution_normalization_with_subscribe_rule` 的 `rust` 后端行：与 `[python]` 行同预期，只保留 `[python]`。
- `test_global_parenthesized_tmdb_rule_routes_to_python_parser_when_included_via_global` 已保留（`customwords-0016`，`accelerator="fake"`）；`test_resolve_custom_words_deduplicates_global_expansion_and_ignores_recursive_token` 已保留（`customwords-0017`，`entry=words_matcher`）。

### 7.3 其他识别测试

- `tests/domain/recognition/test_anime_source_metainfo.py::test_metainfo_normalizes_zero_identity_from_old_rust_extension`：mock 旧 Rust 扩展返回 `themoviedb`/`0`，断言的是边界归一化，不是真实文件名解析。
- `tests/domain/recognition/test_metavideo_state.py::test_metavideo_keeps_transient_token_state_out_of_result_model`：只断言 `_continue_flag` 等内部临时字段不存在，不是识别字段。
- `tests/domain/recognition/test_content_variant.py::test_content_variant_lru_cache_hits_and_clears`、`test_content_variant_multi_rule_prefilter_bundle`：LRU 缓存与规则预检内部行为；`test_metainfo_rust_native_and_fallback_parity` 中 `_meta_from_rust` 的 mock 字典分支未收录，真实 `MetaVideo`/`MetaInfo`/`MetaInfoPath` 分支已收录为 `variant-0038..0041`（其中 `variant-0039` 另含 `normalize_content_variant_key` 断言）。
- `tests/domain/recognition/test_release_group.py`、`test_words_literal_prefilter.py`：发布组匹配、WordsMatcher 字面量预检内部行为，无 MetaInfo 字段预期。
- `tests/domain/recognition/test_metamusic.py`、`tests/adapters/system/test_metamusic_samples.py`、`tests/integration/music/*`：音乐专属识别/标签/匹配用例；本夹具只保留 `test_metainfo.py` 中 3 条音频后缀路由到 `MetaMusic` 的入口行为（`metainfo-0029..0031`），不展开音乐标签、专辑、歌手匹配。
- `tests/integration/recognition/test_recognition_parity.py`：同步/异步计划、缓存、插件回退对称性；`MetaInfo` 只作为载体，没有直接字段预期。
- `tests/integration/recognition/test_recognition_rule_boundaries.py` 其余测试：分类、刮削、过滤、推荐、字幕/音乐等边界；只收录 `test_fin_partial_range_uses_count_in_real_size_filter`、`test_episode_offset_never_rewrites_its_output`、`test_episode_offset_stays_within_nearest_locator_span`。
- `tests/api/media/test_media_recognize_endpoint.py::test_recognize_does_not_treat_non_path_title_as_file_path`：只断言不调用 `MetaInfoPath`，无字段预期；`test_recognize_musicbrainz_source_parses_music_meta` 的预期来自 `MetaMusic.parse_query`（不是 `MetaInfo` 字段），`test_recognize_audio_file_title_uses_music_meta_without_source` 只断言 `audio_format` 非空；音频文件路由已由 `metainfo-0029` 覆盖。`test_recognize_uses_parent_metadata_for_media_file_path` 的两条路径参数与 `test_recognize_returns_meta_info_when_media_lookup_fails` 已收录为 `endpoint-0001..0003`。
- `tests/integration/acceleration/test_rust_accel.py` 其余 MetaInfo/路径用例：与 `titles`/`metainfo` 重复；仅收录不重复的 `test_rust_metainfo_parser_handles_episode_group`。Rust 包装层特有的旧键（如 `tmdbid`、`resource_pix`、`video_encode`）未重复建条目。
- `tests/tooling/benchmarks/test_benchmark_metainfo_rust.py`：基准计时与等价投影测试，不是识别预期。
- `tests/integration/outbox/test_chain_durable_events.py`：持久化/快照 round-trip；`force_video` + 音频扩展配置的 `org_string` 断言未收录（属于序列化边界，不是核心识别字段）。
- `tests/integration/transfer/test_transfer_history_write_path.py`、`test_latest_version_prefilter.py`、`test_transfer_name_preview.py`、`test_transfer_rename_build_event.py`、`test_subscribe_missing_scope.py` 中除已收录外的部分：断言的是整理记录行/模板/过滤行为，不是 MetaInfo 字段；`test_subscribe_missing_scope` 的 `begin_season`/`season_list` 两条已收录。`test_transfer_execution_metadata.py` 的 5 个参数行已全部收录为 `transfer-0002..0006`。
- `tests/integration/media/test_media_interaction.py`、`tests/modules/anilist/test_anilist_media_source.py`、`tests/chain/subscription/test_subscribe_media_id_conflict.py` 等：`MetaInfo` 仅作为匹配/重映射输入，预期断言落在 MediaInfo/匹配结果上，不是识别字段。
- `tests/workflow/runtime/test_workflow_actions.py::test_add_download_only_lack_handles_schema_metainfo`：使用 Schema 层 `MetaInfo` 显式字段，不是领域解析器输入。
- `tests/integration/outbox`、`tests/integration/subscription/test_subscription_episode_numbering.py` 中仅做匹配布尔断言的参数化行：未收录；其中直接断言 `season_list`/`episode_list` 的两条已收录为 `subscription-0003/0004`。

## 8. 校验结果

使用 `python3` 对最终 JSON 校验（不运行 cargo/git，不修改上游），并使用强类型 Rust 测试校验：

- JSON 可解析；顶层为对象 `{ "runtime_profiles": { ... }, "cases": [ ... ] }`，`runtime_profiles` 为对象、`cases` 为 list。
- 条目数：**407**；唯一 `id`：**407**（无重复）；每个前缀的编号从 `0001` 连续到该前缀总数。
- 必填字段 `id`/`input`/`is_path`/`expected`/`source`/`options` 全部齐全；`is_path=true` 条目均含 `input.path`，`is_path=false` 条目均含 `input.title`；`expected` 均为非空断言对象；所有 407 条 case 均含 `options.runtime_profile`，且引用的 profile 命中顶层 `runtime_profiles`；顶层只定义 5 个 profile 且全部被引用，无死 profile；case 内不再内联运行时配置。
- `is_path=true`：**71**；`is_path=false`：**336**。
- 条目类型分布（`entry`）：`metainfo` 291、`content_variant` 37、`is_anime` 32、`find_metainfo` 13、`metavideo` 10、`subtitle` 7、`torrent` 7、`words_matcher` 5、`endpoint` 3、`snapshot` 2。
- `options` 唯一键集合（8 个）：`content_variant_rules`, `custom_words`, `global_custom_words`, `isfile`, `media_season`, `mtype`, `runtime_profile`, `web_source`。
- `expected` 唯一键集合（49 个）：
  `apply_words`, `artists`, `audio_codec`, `audio_format`, `begin_episode`, `begin_season`, `cn_name`, `cn_name_contains`, `cn_name_nonempty`, `cn_name_not_contains`, `cn_name_not_equals`, `content_variant`, `content_variant_key`, `en_name`, `end_episode`, `end_season`, `episode`, `episode_group`, `episode_list`, `fps`, `is_anime`, `kind`, `media_id`, `media_source`, `name`, `name_nonempty`, `org_string`, `original_name`, `parsed_title`, `parsed_title_stripped`, `part`, `pix`, `resource_effect`, `resource_team`, `resource_term_contains`, `resource_type`, `restype`, `restype_startswith`, `season`, `season_episode`, `season_list`, `subtitle`, `title`, `total_episode`, `type`, `video_bit`, `video_codec`, `web_source`, `year`。
- `runtime_profile` 覆盖：**407/407** 条 case 全部引用 profile，5 个 profile 均被引用/无死 profile；profile 引用计数：`default_rust` 169、`default_none` 150、`mkv_only` 85、`mkv_ass` 2、`default_fake` 1；按 case 汇总的 `accelerator` 分布：`rust` 169、`none` 237、`fake` 1；`media_extensions` 长度分布：61 项 320、1 项（仅 `.mkv`）85、2 项（`.mkv`+`.ass`）2；`audio_extensions` 长度分布：38 项 322、空列表 85；`api_media_extensions` 全部为 18 项。
- 五元组 `(entry, input, is_path, options, expected)`（另含 `forbidden_fields`、`forbidden_title_substrings` 及解析后的 `RuntimeConfig`）重复：**0**。按 `(input, is_path, expected)` 的三元组同形：9 组，均为有意保留的 entry/options/media_season 变体（见 §6）。
- 来源函数存在性：407 条的 `source` 文件均存在，测试函数名均能在对应上游文件中找到（`titles` 为 `meta_cases[i]`）；非参数化函数均无下标，所有 `pytest.mark.parametrize` 来源均带参数标签。
- 字面输入抽查：未被 f-string/拼接构造的输入字符串均能在上游源文件中找到；构造型输入（如 `某片名 2026[...]`、`/tv/... E06.mkv`、`[测试字幕组]...`）按上游参数化模板逐字拼接。
- 强类型 Rust 测试：`FixtureFile`/`Case`/`CaseInput`/`CaseOptions`/`RuntimeConfig`/`ExpectedFields` 全部使用 `#[serde(deny_unknown_fields)]`；`FixtureFile` 要求顶层 `runtime_profiles` 与 `cases`，`options.runtime_profile` 必填并解析到 profile，未知 profile 报错带 case id 与 profile 名，未引用 profile 报错并列出名字；`CaseKey` 纳入解析后的 `RuntimeConfig`；`ExpectedFields` 区分显式 `null` 与键缺失；`options.media_season` 也区分 `null`/整数/缺失；校验覆盖 id 连续性、来源格式、entry 选项归属、endpoint 原始标题、snapshot web_source、transfer `media_season`、`expected.year` 必须出现在输入文本中的语料一致性约束（这是夹具完整性检查，不是识别器规则）。
- 运行结果：`cargo fmt --all -- --check` 通过；`cargo test -p omni-meta` 通过（`metainfo_golden_cases` 15 个测试全部通过）；`cargo clippy -p omni-meta --all-targets -- -D warnings` 通过。mutation 测试覆盖未知顶层/profile 定义/input/options/expected 字段、非法 `entry`、非法 `options.mtype`/`forbidden_fields`/expected/input/runtime 类型、缺失 `runtime_profile`、未知 `runtime_profile`、未引用 profile、`source="x"`、`expected.year="9999"`、空白 `input.title`/`input.path`/`input.original_title`、重复 id、非连续 id、重复五元组 body。

## 9. 复现提取的方法（无代码）

1. 固定只读快照 `历史只读快照（未随仓库分发）`（HEAD `eba3840`），不写入、不执行 cargo/git。
2. 对 `tests/fixtures/recognition/titles.py` 的 `meta_cases` 做字面量读取，保留 `title`/`subtitle`/`path`/`target` 原值；标题用例补上 `custom_words=["#"]`（上游 `test_metainfo` 的传参），路径用例走 `MetaInfoPath`。
3. 对每个测试文件，按函数名定位 `pytest.mark.parametrize` 的字面量表并展开笛卡尔积；对非参数化的单例测试，逐条对照函数体内的 `MetaInfo(...)`/`MetaInfoPath(...)`/`find_metainfo(...)`/`MetaVideo(...)` 输入与 `assert` 行，把断言字段抄入 `expected`。同一非参数化函数内的循环/分支产生多条条目时共享函数级 `source`，不造伪下标。
4. 按上游实际入口区分 `entry`：`MetaInfo`/`MetaInfoPath`（省略）、`torrent`（`_torrent_meta`）、`subtitle`（`_build_subtitle_meta`）、`snapshot`（`MetaInfoSnapshot.from_meta`）、`endpoint`（`recognize`）、`find_metainfo`、`metavideo`、`is_anime`、`content_variant`、`words_matcher`；记录 `options`（`global_custom_words`、`mtype`、`isfile`、`content_variant_rules`、`custom_words`、`media_season`、`web_source`）。
5. 扫描 recognition runtime：读取 `app/domain/meta/runtime.py`、`app/testing/bootstrap.py`、`app/startup/composition/domain.py`、`tests/conftest.py` 的 API 运行时配置，以及各测试中的 `configure_recognition_runtime`/monkeypatch；为每条用例确定实际生效的 `media_extensions`/`audio_extensions`/`accelerator`/`api_media_extensions`。测试 bootstrap 默认值来自 settings，而不是模块级空默认。将 407 条 case 的配置收敛为 5 个顶层 `runtime_profiles`，每条 case 以 `options.runtime_profile` 引用，扩展名数组内容保持原值不变。
6. 为每条生成 `source`：非参数化函数不带下标；参数化函数带 pytest 默认 id 或可读参数标签；`titles` 用 `meta_cases[i]`；清理所有非参数化函数上的伪 `[i]`。
7. 以五元组 `(entry, input, is_path, options, expected)`、由 `options.runtime_profile` 解析出的 `RuntimeConfig`（另含负向约束）为键去重，并保留 entry/options/media_season 有意区分的同形条目；按前缀重新连续编号。
8. 用 `python3` 做 JSON 解析、顶层 `runtime_profiles`/`cases` 结构、必填字段、唯一 ID、前缀连续性、路径/标题输入形态、profile 引用完整性、重复五元组、来源文件存在性、来源函数存在性、参数化后缀合法性校验，并统计各前缀条数、`entry` 分布、profile 引用分布与 `expected` 字段集合。
9. 用强类型 Rust 测试校验 `FixtureFile` schema、profile 引用与语料不变量，并用 mutation 单测验证非法类型/未知字段/未知或未引用 profile/缺失 profile/来源/年份/重复条目会失败。

## 10. 未决点与使用注意

- 上游 `titles.py::meta_cases` 实际为 **81** 条（任务描述中的“约 200+”与快照不符）；本夹具以快照实际数量为准。
- 上游测试在 Python 与 Rust 两个后端上重复执行；本夹具只保留一份输入/预期（通常来自默认/Python 入口），不区分后端。`customwords-*` 的 28 个变体条目保留 Python canonical 行，Rust 行与 Python 行同预期；`tags-*` 同理。
- `find_metainfo`、`metavideo`、`is_anime`、`content_variant`、`words_matcher`、`torrent`、`subtitle`、`snapshot`、`endpoint` 是子阶段/子入口条目，Phase 2 回归器需要按 `entry` 分派，不能全部当作 `MetaInfo` 顶层调用。
- `options.runtime_profile` 是每条 case 的必填引用，指向顶层 `runtime_profiles` 的 5 个 profile 之一；profile 记录的是测试 bootstrap 后的实际运行时：默认 `media_extensions` 61 项、`audio_extensions` 38 项、`api_media_extensions` 18 项。回归器必须先解析 profile 再注入运行时，不能静默回退默认配置；不要按 `runtime.py` 的模块级空默认执行；忽略 `audio_extensions` 会使 `metainfo-0029..0031` 的音乐路由失败，忽略 `api_media_extensions` 会使 `endpoint-0001/0002` 的路径分支失败。`metainfo-0009/0010`、`tags-*`、`metainfo-0014/0015` 是显式覆盖项（前两者引用 `mkv_only`，后者引用 `mkv_ass`）。
- `global_custom_words`、`mtype`、`isfile`、`content_variant_rules`、`custom_words`、`media_season`、`web_source` 是上游测试的运行时配置/入口参数，不在 `input.title` 中；忽略这些选项会导致 `customwords-*`、`download-0001`、`subscription-0003`、`metavideo-0003..0009`、`variant-0035..0037`、`endpoint-0003`、`transfer-0004/0006`、`metainfo-0008` 等用例结果不符。
- `transfer-0004` 与 `transfer-0006` 的 `options.media_season` 分别为 `0` 与 `3`，`transfer-0002/0003/0005` 为显式 `null`；`options.media_season` 是媒体季覆盖轴，不等同于 `expected.begin_season`（后者是文件名解析结果，`transfer-0004/0006` 为 2）。`transfer-0002..0004/0006` 的 `begin_season` 是 §4.4 补充期望；`transfer-0005` 只记录直接断言的 `begin_episode: 4`。
- `endpoint-0001/0002` 的 `input.path` 是路径规范化后的值，`expected.title` 必须是 `input.original_title`（原始标题，Windows 用例含反斜杠）；不要用规范化路径覆盖原始标题。
- `metainfo-0008` 是 `entry=snapshot`：先在 MetaInfo 上设置 `options.web_source="Amazon"`，再取快照，`expected.web_source` 必须是 `"Amazon"`；不要把快照字段混入默认 `MetaInfo` 入口，也不要把 `kind` 当作普通 MetaInfo 字段。
- `variant-0039` 的 `content_variant_key` 是 `normalize_content_variant_key` 的直接断言；`variant-0040` 是 MetaVideo 的 `content_variant`，`variant-0041` 是 MetaVideo snapshot 的 `content_variant`，三者覆盖的入口不同。
- 约束键（`*_contains`、`*_startswith`、`*_nonempty`、`*_not_equals`、`parsed_title_stripped`）需要回归器实现，不是普通精确值。
- 负向断言（`forbidden_fields`、`forbidden_title_substrings`）需要回归器检查字段/子串不存在；只比对 `expected` 会漏掉这些约束。
- 3 条音乐路由用例（`metainfo-0029..0031`）保留在夹具中；若 `omni-meta` Phase 2 只实现视频解析，可显式跳过 `type="音乐"` 条目，但不要误删视频用例。
- 个别上游用例的预期是条件/范围断言（如 `if meta.cn_name`、`edition.startswith`、`"简体" in cn_name`），夹具用约束键保留其原语义，不臆造完整值。
- §4.4 的补充期望（`transfer-0002..0004`、`transfer-0006` 的 `begin_season`、`boundaries-0002..0004` 的 `apply_words`、`workflow-0002` 的 `begin_season`、`anime-0006` 的 `forbidden_title_substrings`、`rustaccel-0001` 的 `media_source`/`media_id`、`sourcesel-0001` 的 `type`、`sourcesel-0002` 的 `media_source`/`media_id`）与上游行为一致但并非上游直接断言；若回归器只校验直接断言，可跳过这些键，但需在测试报告中注明。
- `expected` 中的 `null` 表示该字段应为空/`None`（如 `begin_season is None`、`original_name is None`）；除 §4.4 列出的补充期望外，未断言的字段不会出现在 `expected` 中。强类型夹具校验把“显式 `null`”与“键缺失”分开，且要求非空 `expected.year` 必须出现在输入文本中（语料一致性守卫，不是识别器规则）。
