package dev.bicycle.app.ui.screens

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone

/** Editable engine settings, compared as one value to detect unsaved changes. */
private data class EngineDraft(
    val threads: String,
    val kvType: String,
    val loadMode: String,
    val ctxCap: String,
    val gpuLayers: String,
)

/**
 * Keeps drafts and their "last saved" baseline across rotation and process
 * death; otherwise the page falsely reports unsaved changes after a restart.
 */
private val EngineDraftSaver = listSaver<EngineDraft, String>(
    save = { listOf(it.threads, it.kvType, it.loadMode, it.ctxCap, it.gpuLayers) },
    restore = { EngineDraft(it[0], it[1], it[2], it[3], it[4]) },
)

private fun EnginePrefs.draft() = EngineDraft(
    threads = threads.toString(),
    kvType = kvType,
    loadMode = loadMode,
    ctxCap = ctxCap.toString(),
    gpuLayers = gpuLayers.toString(),
)

private fun EnginePrefs.applyDraft(draft: EngineDraft) {
    threads = draft.threads.toIntOrNull() ?: 0
    kvType = draft.kvType
    loadMode = draft.loadMode
    ctxCap = draft.ctxCap.toIntOrNull() ?: 0
    gpuLayers = draft.gpuLayers.toIntOrNull() ?: 0
}

private val DEFAULT_ENGINE_DRAFT = EngineDraft(
    threads = "0",
    kvType = EnginePrefs.KV_Q8_0,
    loadMode = EnginePrefs.LOAD_MLOCK,
    ctxCap = "0",
    gpuLayers = "0",
)

/**
 * 模型优化: engine tuning stored on the phone and applied on the next model
 * load. A detail page of 设置 so the main page stays short.
 */
@Composable
fun TuningScreen(
    onOpenModels: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()

    val engine = remember { EnginePrefs(context) }
    var engineDraft by rememberSaveable(stateSaver = EngineDraftSaver) {
        mutableStateOf(engine.draft())
    }
    var engineBaseline by rememberSaveable(stateSaver = EngineDraftSaver) {
        mutableStateOf(engine.draft())
    }
    var advancedExpanded by rememberSaveable { mutableStateOf(false) }
    val engineDirty = engineDraft != engineBaseline
    // Set on the 模型 page; refreshed on resume because this page may be
    // restored from the back stack with a stale value.
    var defaultModel by remember { mutableStateOf(engine.defaultModel) }
    var lastNCtx by remember { mutableStateOf(engine.lastNCtx) }

    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) {
        defaultModel = engine.defaultModel
        lastNCtx = engine.lastNCtx
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .imePadding()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        SectionCard("当前运行", icon = Icons.Filled.Memory) {
            InfoRow("当前模型", status.activeModel.ifEmpty { "未加载" })
            InfoRow("上次上下文", if (lastNCtx > 0) lastNCtx.toString() else "-")
            InfoRow("默认模型", defaultModel.ifEmpty { "未设置" })
            TextButton(onClick = onOpenModels) { Text("在模型页设置默认模型") }
        }

        SectionCard(
            "推理参数",
            icon = Icons.Filled.Tune,
            trailing = { if (engineDirty) StatusChip("未保存", Tone.Warn) },
        ) {
            Text(
                "保存在本机，每次加载模型时应用，重启 App 后仍然有效。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )

            GroupLabel("推理")
            OutlinedTextField(
                value = engineDraft.threads,
                onValueChange = { value ->
                    engineDraft = engineDraft.copy(threads = value.filter(Char::isDigit).take(2))
                },
                label = { Text("线程数") },
                supportingText = {
                    Text("0 = 自动：优先用大核（本机 ${DeviceInfo.cpuCores()} 核）；超过核心数不会更快")
                },
                singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                modifier = Modifier.fillMaxWidth(),
            )

            Text("KV 缓存精度", style = MaterialTheme.typography.bodyMedium)
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                TuningChip("F16", engineDraft.kvType == EnginePrefs.KV_F16) {
                    engineDraft = engineDraft.copy(kvType = EnginePrefs.KV_F16)
                }
                TuningChip("Q8_0", engineDraft.kvType == EnginePrefs.KV_Q8_0) {
                    engineDraft = engineDraft.copy(kvType = EnginePrefs.KV_Q8_0)
                }
                TuningChip("Q4_0", engineDraft.kvType == EnginePrefs.KV_Q4_0) {
                    engineDraft = engineDraft.copy(kvType = EnginePrefs.KV_Q4_0)
                }
            }
            TuningHint(
                when (engineDraft.kvType) {
                    EnginePrefs.KV_F16 -> "精度最高、最占内存；大上下文时更容易内存不足。"
                    EnginePrefs.KV_Q4_0 -> "最省内存，长上下文也能放下，回答质量略降。"
                    else -> "默认值：质量与内存平衡，推荐。"
                },
            )

            GroupLabel("内存与加载")
            Text("模型加载方式", style = MaterialTheme.typography.bodyMedium)
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                TuningChip("自动", engineDraft.loadMode == EnginePrefs.LOAD_AUTO) {
                    engineDraft = engineDraft.copy(loadMode = EnginePrefs.LOAD_AUTO)
                }
                TuningChip("mmap", engineDraft.loadMode == EnginePrefs.LOAD_MMAP) {
                    engineDraft = engineDraft.copy(loadMode = EnginePrefs.LOAD_MMAP)
                }
                TuningChip("mlock", engineDraft.loadMode == EnginePrefs.LOAD_MLOCK) {
                    engineDraft = engineDraft.copy(loadMode = EnginePrefs.LOAD_MLOCK)
                }
                TuningChip("mmap + mlock", engineDraft.loadMode == EnginePrefs.LOAD_MMAP_MLOCK) {
                    engineDraft = engineDraft.copy(loadMode = EnginePrefs.LOAD_MMAP_MLOCK)
                }
            }
            TuningHint(
                when (engineDraft.loadMode) {
                    EnginePrefs.LOAD_AUTO -> "由引擎决定：能映射就映射。"
                    EnginePrefs.LOAD_MMAP -> "省内存，但共享存储上的页面会被回收，解码可能变慢。"
                    EnginePrefs.LOAD_MLOCK -> "默认：模型常驻内存，解码最快，占用内存也最多。"
                    else -> "映射并锁定：兼顾按需读取与常驻。"
                },
            )

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable { advancedExpanded = !advancedExpanded }
                    .padding(vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    "高级选项",
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.weight(1f),
                )
                Icon(
                    if (advancedExpanded) Icons.Filled.ExpandLess else Icons.Filled.ExpandMore,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            AnimatedVisibility(visible = advancedExpanded) {
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    OutlinedTextField(
                        value = engineDraft.ctxCap,
                        onValueChange = { value ->
                            engineDraft = engineDraft.copy(ctxCap = value.filter(Char::isDigit).take(6))
                        },
                        label = { Text("上下文上限") },
                        supportingText = {
                            Text("0 = 不限制。路由端默认请求 8192；调小可省内存但会截断上下文。")
                        },
                        singleLine = true,
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                        modifier = Modifier.fillMaxWidth(),
                    )
                    OutlinedTextField(
                        value = engineDraft.gpuLayers,
                        onValueChange = { value ->
                            engineDraft = engineDraft.copy(gpuLayers = value.filter(Char::isDigit).take(3))
                        },
                        label = { Text("GPU 层数") },
                        supportingText = { Text("0 = 仅 CPU；GPU 加速版本可填 99 全部卸载。") },
                        singleLine = true,
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            }

            HorizontalDivider()
            Row(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Button(
                    onClick = {
                        engine.applyDraft(engineDraft)
                        engineBaseline = engineDraft
                        UiMessages.show("已保存，下次加载模型时生效")
                    },
                    enabled = engineDirty,
                ) { Text("保存") }
                TextButton(
                    onClick = {
                        engineDraft = DEFAULT_ENGINE_DRAFT
                        UiMessages.show("已填入默认值，保存后生效")
                    },
                    enabled = engineDraft != DEFAULT_ENGINE_DRAFT,
                ) { Text("恢复默认值") }
            }
        }
    }
}

/** Small heading that groups related controls inside one card. */
@Composable
private fun GroupLabel(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.labelLarge,
        color = MaterialTheme.colorScheme.primary,
    )
}

@Composable
private fun TuningChip(label: String, selected: Boolean, onClick: () -> Unit) {
    FilterChip(selected = selected, onClick = onClick, label = { Text(label) })
}

/** One-line explanation of the currently selected tuning option. */
@Composable
private fun TuningHint(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}
