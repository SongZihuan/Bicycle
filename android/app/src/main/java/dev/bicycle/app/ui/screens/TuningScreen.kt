package dev.bicycle.app.ui.screens

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.RestartAlt
import androidx.compose.material.icons.filled.Save
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.profileOf
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily

private data class EngineDraft(
    val threads: String,
    val kvType: String,
    val loadMode: String,
    val ctxCap: String,
    val gpuLayers: String,
)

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
 * 模型优化: interactive engine parameters applied on model load.
 */
@Composable
fun TuningScreen(
    onOpenModels: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val cpuCores = remember { DeviceInfo.cpuCores() }

    val engine = remember { EnginePrefs(context) }
    var engineDraft by rememberSaveable(stateSaver = EngineDraftSaver) {
        mutableStateOf(engine.draft())
    }
    var engineBaseline by rememberSaveable(stateSaver = EngineDraftSaver) {
        mutableStateOf(engine.draft())
    }
    var advancedExpanded by rememberSaveable { mutableStateOf(false) }
    val engineDirty = engineDraft != engineBaseline

    var defaultModel by remember { mutableStateOf(engine.defaultModel) }
    var lastNCtx by remember { mutableIntStateOf(engine.lastNCtx) }

    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) {
        defaultModel = engine.defaultModel
        lastNCtx = engine.lastNCtx
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .imePadding()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        SectionCard(
            title = "当前驻留状态",
            icon = Icons.Filled.Memory,
            trailing = {
                if (status.activeModel.isNotEmpty()) {
                    StatusChip("运行中", Tone.Ok, withDot = true)
                } else {
                    StatusChip("待命", Tone.Neutral)
                }
            },
        ) {
            InfoRow(
                "当前驻留模型",
                if (status.activeModel.isNotEmpty()) profileOf(status.activeModel).displayName else "未加载",
            )
            InfoRow(
                "最近上下文窗口",
                if (lastNCtx > 0) "$lastNCtx tokens" else "由路由端决定",
                mono = lastNCtx > 0,
            )
            InfoRow(
                "默认预载模型",
                if (defaultModel.isNotEmpty()) profileOf(defaultModel).displayName else "未设置",
            )
            Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                TextButton(onClick = onOpenModels) {
                    Text("前往本地模型库管理默认预载 →")
                }
            }
        }

        SectionCard(
            title = "推荐参数",
            subtitle = "保存在本机，下次加载或切换模型时自动生效",
            icon = Icons.Filled.Tune,
            highlighted = engineDirty,
            trailing = { if (engineDirty) StatusChip("未保存", Tone.Warn) },
        ) {
            GroupLabel("CPU 线程调度（本机 $cpuCores 核）")
            val threadPresets = remember(cpuCores) {
                buildList {
                    add("0" to "自动 (推荐)")
                    listOf(4, 6, 8).filter { it <= cpuCores }.forEach {
                        add(it.toString() to "$it 线程")
                    }
                }
            }
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                threadPresets.forEach { (valStr, label) ->
                    FilterChip(
                        selected = engineDraft.threads == valStr,
                        onClick = { engineDraft = engineDraft.copy(threads = valStr) },
                        label = { Text(label) },
                    )
                }
            }
            OutlinedTextField(
                value = engineDraft.threads,
                onValueChange = { value ->
                    engineDraft = engineDraft.copy(threads = value.filter(Char::isDigit).take(2))
                },
                label = { Text("自定义线程数") },
                supportingText = {
                    Text("0 = 自动优先绑定性能大核；超过物理大核数量通常反而因调度开销降速")
                },
                singleLine = true,
                shape = RoundedCornerShape(12.dp),
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                modifier = Modifier.fillMaxWidth(),
            )

            HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)

            GroupLabel("KV 缓存量化精度")
            OptionChoiceCard(
                title = "Q8_0 · 均衡推荐",
                badge = "默认",
                detail = "显存/内存占用减半，生成质量几乎无损，适合绝大多数手机。",
                selected = engineDraft.kvType == EnginePrefs.KV_Q8_0,
                onClick = { engineDraft = engineDraft.copy(kvType = EnginePrefs.KV_Q8_0) },
            )
            OptionChoiceCard(
                title = "F16 · 原始半精度",
                badge = null,
                detail = "精度最高但最占内存，长上下文时在中小内存手机上易触发 OOM。",
                selected = engineDraft.kvType == EnginePrefs.KV_F16,
                onClick = { engineDraft = engineDraft.copy(kvType = EnginePrefs.KV_F16) },
            )
            OptionChoiceCard(
                title = "Q4_0 · 极致省内存",
                badge = null,
                detail = "大幅压缩长对话 KV 占用，能容纳更大上下文，推理细节略有折损。",
                selected = engineDraft.kvType == EnginePrefs.KV_Q4_0,
                onClick = { engineDraft = engineDraft.copy(kvType = EnginePrefs.KV_Q4_0) },
            )

            HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)

            GroupLabel("权重内存加载策略")
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                TuningChip("mlock (推荐)", engineDraft.loadMode == EnginePrefs.LOAD_MLOCK) {
                    engineDraft = engineDraft.copy(loadMode = EnginePrefs.LOAD_MLOCK)
                }
                TuningChip("mmap + mlock", engineDraft.loadMode == EnginePrefs.LOAD_MMAP_MLOCK) {
                    engineDraft = engineDraft.copy(loadMode = EnginePrefs.LOAD_MMAP_MLOCK)
                }
                TuningChip("mmap", engineDraft.loadMode == EnginePrefs.LOAD_MMAP) {
                    engineDraft = engineDraft.copy(loadMode = EnginePrefs.LOAD_MMAP)
                }
                TuningChip("自动", engineDraft.loadMode == EnginePrefs.LOAD_AUTO) {
                    engineDraft = engineDraft.copy(loadMode = EnginePrefs.LOAD_AUTO)
                }
            }
            TuningHint(
                when (engineDraft.loadMode) {
                    EnginePrefs.LOAD_AUTO -> "由引擎自动判定：支持内存映射时优先使用映射。"
                    EnginePrefs.LOAD_MMAP -> "最省空闲内存，但 Android 共享存储 (FUSE) 页面易被回收导致解码降速。"
                    EnginePrefs.LOAD_MLOCK -> "默认推荐：将权重锁定常驻物理内存，避免 FUSE 反复读盘，解码速率最稳最快。"
                    else -> "文件映射后同时锁定物理页：兼顾快速加载与常驻吞吐。"
                },
            )

            HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)

            // Collapsible Advanced Parameters
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable { advancedExpanded = !advancedExpanded }
                    .padding(vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text("高级限制与硬件卸载", style = MaterialTheme.typography.titleSmall)
                    Text(
                        "上下文窗口上限 · Vulkan GPU 层数",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Icon(
                    if (advancedExpanded) Icons.Filled.ExpandLess else Icons.Filled.ExpandMore,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            AnimatedVisibility(visible = advancedExpanded) {
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    val ctxPresets = listOf("0" to "不限制", "4096" to "4K", "8192" to "8K", "16384" to "16K")
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        ctxPresets.forEach { (valStr, label) ->
                            FilterChip(
                                selected = engineDraft.ctxCap == valStr,
                                onClick = { engineDraft = engineDraft.copy(ctxCap = valStr) },
                                label = { Text("上下文 $label") },
                            )
                        }
                    }
                    OutlinedTextField(
                        value = engineDraft.ctxCap,
                        onValueChange = { value ->
                            engineDraft = engineDraft.copy(ctxCap = value.filter(Char::isDigit).take(6))
                        },
                        label = { Text("上下文上限") },
                        supportingText = {
                            Text("0 = 不限制（PC 端默认请求 8192）；小内存设备可限制为 4096 防止闪退。")
                        },
                        singleLine = true,
                        shape = RoundedCornerShape(12.dp),
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                        modifier = Modifier.fillMaxWidth(),
                    )
                    OutlinedTextField(
                        value = engineDraft.gpuLayers,
                        onValueChange = { value ->
                            engineDraft = engineDraft.copy(gpuLayers = value.filter(Char::isDigit).take(3))
                        },
                        label = { Text("GPU 卸载层数") },
                        supportingText = { Text("0 = 纯 CPU 推理；开启 Vulkan 编译的 APK 可填 99 全部卸载。") },
                        singleLine = true,
                        shape = RoundedCornerShape(12.dp),
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            }

            HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                OutlinedButton(
                    onClick = {
                        engineDraft = DEFAULT_ENGINE_DRAFT
                        UiMessages.show("已填入推荐默认值，点击「保存配置」生效")
                    },
                    enabled = engineDraft != DEFAULT_ENGINE_DRAFT,
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.RestartAlt, contentDescription = null)
                    Spacer(Modifier.width(4.dp))
                    Text("恢复默认")
                }
                Button(
                    onClick = {
                        engine.applyDraft(engineDraft)
                        engineBaseline = engineDraft
                        UiMessages.show("推理参数已保存，下次加载模型时生效")
                    },
                    enabled = engineDirty,
                    modifier = Modifier.weight(1f).height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.Save, contentDescription = null)
                    Spacer(Modifier.width(6.dp))
                    Text("保存配置")
                }
            }
        }
    }
}

@Composable
private fun OptionChoiceCard(
    title: String,
    badge: String?,
    detail: String,
    selected: Boolean,
    onClick: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(12.dp)
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick),
        shape = shape,
        color = if (selected) tokens.brandContainer.copy(alpha = 0.55f) else tokens.cardSurfaceSubtle,
        border = BorderStroke(
            width = if (selected) 1.5.dp else 1.dp,
            color = if (selected) MaterialTheme.colorScheme.primary else tokens.cardBorder,
        ),
    ) {
        Column(
            modifier = Modifier.padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(
                    title,
                    style = MaterialTheme.typography.titleSmall.copy(
                        fontFamily = MonoFontFamily,
                        fontWeight = FontWeight.Bold,
                    ),
                    color = if (selected) {
                        MaterialTheme.colorScheme.primary
                    } else {
                        MaterialTheme.colorScheme.onSurface
                    },
                    modifier = Modifier.weight(1f),
                )
                if (badge != null) {
                    StatusChip(badge, if (selected) Tone.Brand else Tone.Neutral)
                }
            }
            Text(
                detail,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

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

@Composable
private fun TuningHint(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}
