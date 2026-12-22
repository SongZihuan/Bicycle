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
import dev.bicycle.app.worker.WorkerService
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import org.json.JSONObject
import java.util.Locale

private data class EngineDraft(
    val autoTune: Boolean,
    val threads: String,
    val threadsManual: Boolean,
    val kvType: String,
    val kvManual: Boolean,
    val loadMode: String,
    val loadManual: Boolean,
    val ctxCap: String,
    val ctxManual: Boolean,
    val gpuLayers: String,
    val gpuManual: Boolean,
)

private fun Boolean.flag(): String = if (this) "1" else "0"

private fun String.flag(): Boolean = this == "1"

private val EngineDraftSaver = listSaver<EngineDraft, String>(
    save = {
        listOf(
            it.autoTune.flag(),
            it.threads,
            it.threadsManual.flag(),
            it.kvType,
            it.kvManual.flag(),
            it.loadMode,
            it.loadManual.flag(),
            it.ctxCap,
            it.ctxManual.flag(),
            it.gpuLayers,
            it.gpuManual.flag(),
        )
    },
    restore = {
        EngineDraft(
            autoTune = it[0].flag(),
            threads = it[1],
            threadsManual = it[2].flag(),
            kvType = it[3],
            kvManual = it[4].flag(),
            loadMode = it[5],
            loadManual = it[6].flag(),
            ctxCap = it[7],
            ctxManual = it[8].flag(),
            gpuLayers = it[9],
            gpuManual = it[10].flag(),
        )
    },
)

private fun EnginePrefs.draft() = EngineDraft(
    autoTune = autoTune,
    threads = threads.toString(),
    threadsManual = threadsManual,
    kvType = kvType,
    kvManual = kvManual,
    loadMode = loadMode,
    loadManual = loadManual,
    ctxCap = ctxCap.toString(),
    ctxManual = ctxManual,
    gpuLayers = gpuLayers.toString(),
    gpuManual = gpuManual,
)

private fun EnginePrefs.applyDraft(draft: EngineDraft) {
    autoTune = draft.autoTune
    threads = draft.threads.toIntOrNull() ?: 0
    threadsManual = draft.threadsManual
    kvType = draft.kvType
    kvManual = draft.kvManual
    loadMode = draft.loadMode
    loadManual = draft.loadManual
    ctxCap = draft.ctxCap.toIntOrNull() ?: 0
    ctxManual = draft.ctxManual
    gpuLayers = draft.gpuLayers.toIntOrNull() ?: 0
    gpuManual = draft.gpuManual
}

private val DEFAULT_ENGINE_DRAFT = EngineDraft(
    autoTune = true,
    threads = "0",
    threadsManual = false,
    kvType = EnginePrefs.KV_Q8_0,
    kvManual = false,
    loadMode = EnginePrefs.LOAD_MLOCK,
    loadManual = false,
    ctxCap = "0",
    ctxManual = false,
    gpuLayers = "0",
    gpuManual = false,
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
    var calibrationRevision by remember { mutableIntStateOf(0) }
    val calibration = remember(status.calibrationResult, status.activeModel, calibrationRevision) {
        engine.calibration()
    }
    val calibrationMatches = remember(status.activeModel, calibrationRevision) {
        engine.calibrationValid(status.activeModel)
    }
    val calibrationApplies = engineDraft.autoTune &&
        !engineDraft.threadsManual &&
        calibrationMatches

    var defaultModel by remember { mutableStateOf(engine.defaultModel) }
    var lastNCtx by remember { mutableIntStateOf(engine.lastNCtx) }

    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) {
        defaultModel = engine.defaultModel
        lastNCtx = engine.lastNCtx
        calibrationRevision++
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
                "最近请求上下文",
                if (lastNCtx > 0) "$lastNCtx tokens" else "由路由端决定",
                mono = lastNCtx > 0,
            )
            if (status.engineConfig.isNotEmpty()) {
                InfoRow("最近加载参数", engineConfigSummary(status.engineConfig))
            }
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
            title = "设备校准",
            subtitle = "CPU 线程实测；只在自动模式下填补未指定参数",
            icon = Icons.Filled.Tune,
            trailing = {
                when {
                    status.calibrating -> StatusChip("校准中", Tone.Warn, withDot = true)
                    calibration == null -> Unit
                    calibrationApplies -> StatusChip("已应用", Tone.Ok)
                    calibrationMatches -> StatusChip("用户优先", Tone.Neutral)
                    else -> StatusChip("不适用", Tone.Neutral)
                }
            },
        ) {
            Text(
                "用当前模型测量不同线程数的解码/预填速度。结果下次加载生效，只用于未指定的参数，并按机型和模型保存。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Button(
                    onClick = { WorkerService.calibrate(context) },
                    enabled = status.serviceRunning &&
                        status.activeModel.isNotEmpty() &&
                        !status.calibrating,
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Text(if (status.calibrating) "校准中…" else "开始校准")
                }
                OutlinedButton(
                    onClick = {
                        engine.clearCalibration()
                        WorkerState.publishCalibration()
                        calibrationRevision++
                    },
                    enabled = calibration != null && !status.calibrating,
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Text("清除结果")
                }
            }
            if (status.calibrationError.isNotEmpty()) {
                Text(
                    status.calibrationError,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                )
            }
            if (calibration != null) {
                InfoRow("校准结果", calibrationSummary(calibration))
                when {
                    !calibrationMatches -> TuningHint(
                        "这条结果来自 ${engine.calibrationModel.ifEmpty { "其他模型" }}，当前模型不会使用。",
                    )
                    !engineDraft.autoTune -> TuningHint("手动模式下所有参数按下方值生效，校准不参与。")
                    engineDraft.threadsManual -> TuningHint("线程已由用户指定，校准结果不会覆盖。")
                }
            } else if (status.activeModel.isEmpty()) {
                TuningHint("先在手机上加载一个模型，再运行校准。")
            }
        }

        SectionCard(
            title = "推荐参数",
            subtitle = "保存在本机，下次加载或切换模型时自动生效",
            icon = Icons.Filled.Tune,
            highlighted = engineDirty,
            trailing = { if (engineDirty) StatusChip("未保存", Tone.Warn) },
        ) {
            GroupLabel("参数模式")
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                FilterChip(
                    selected = engineDraft.autoTune,
                    onClick = { engineDraft = engineDraft.copy(autoTune = true) },
                    label = { Text("自动推导 (推荐)") },
                )
                FilterChip(
                    selected = !engineDraft.autoTune,
                    onClick = { engineDraft = engineDraft.copy(autoTune = false) },
                    label = { Text("手动") },
                )
            }
            TuningHint(
                if (engineDraft.autoTune) {
                    "引擎按内存和模型自动推导；标记为「用户指定」的参数优先，校准结果只填补未指定项。"
                } else {
                    "手动模式下所有参数都按下方值生效，校准结果不参与。"
                },
            )
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)
                GroupHeader(
                    label = "CPU 线程调度（本机 $cpuCores 核）",
                    manual = engineDraft.threadsManual,
                    showMode = engineDraft.autoTune,
                ) { engineDraft = engineDraft.copy(threadsManual = it) }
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

                    GroupHeader(
                        label = "KV 缓存量化精度",
                        manual = engineDraft.kvManual,
                        showMode = engineDraft.autoTune,
                    ) { engineDraft = engineDraft.copy(kvManual = it) }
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

                    GroupHeader(
                        label = "权重内存加载策略",
                        manual = engineDraft.loadManual,
                        showMode = engineDraft.autoTune,
                    ) { engineDraft = engineDraft.copy(loadManual = it) }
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
                            GroupHeader(
                                label = "上下文窗口上限",
                                manual = engineDraft.ctxManual,
                                showMode = engineDraft.autoTune,
                            ) { engineDraft = engineDraft.copy(ctxManual = it) }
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
                                    Text("0 = 由引擎决定；指定时作为上限，防止长上下文在小内存设备上闪退。")
                                },
                                singleLine = true,
                                shape = RoundedCornerShape(12.dp),
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                                modifier = Modifier.fillMaxWidth(),
                            )
                            GroupHeader(
                                label = "GPU 卸载层数",
                                manual = engineDraft.gpuManual,
                                showMode = engineDraft.autoTune,
                            ) { engineDraft = engineDraft.copy(gpuManual = it) }
                            OutlinedTextField(
                                value = engineDraft.gpuLayers,
                                onValueChange = { value ->
                                    engineDraft = engineDraft.copy(gpuLayers = value.filter(Char::isDigit).take(3))
                                },
                                label = { Text("GPU 卸载层数") },
                                supportingText = { Text("大多数手机没有 GPU 后端，保持自动即可；0 = 纯 CPU，Vulkan 版本可填 99 全部卸载。") },
                                singleLine = true,
                                shape = RoundedCornerShape(12.dp),
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                                modifier = Modifier.fillMaxWidth(),
                            )
                        }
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
                        UiMessages.show(
                            if (engineDraft.autoTune) {
                                "已保存：下次加载时按设备推导，用户指定项优先"
                            } else {
                                "推理参数已保存，下次加载模型时生效"
                            },
                        )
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

/** One-line summary of the JSON published by the `:llm` engine. */
private fun engineConfigSummary(json: String): String {
    val obj = runCatching { JSONObject(json) }.getOrNull() ?: return json
    val kv = obj.optString("kv_type").uppercase().ifEmpty { "?" }
    val load = when (obj.optString("load_mode")) {
        "mlock" -> "mlock"
        "mmap" -> "mmap"
        "mmap_mlock" -> "mmap+mlock"
        else -> "自动"
    }
    return buildString {
        append("ctx ${obj.optInt("n_ctx")} · KV $kv · $load")
        append(" · 线程 ${obj.optInt("n_threads")}/${obj.optInt("n_threads_batch")}")
        append(" · 批 ${obj.optInt("n_batch")}/${obj.optInt("n_ubatch")}")
        val gpu = obj.optInt("n_gpu_layers", 0)
        if (gpu > 0) append(" · GPU $gpu 层")
        val tenthsOfGb = obj.optLong("budget_bytes", 0L) * 10 / (1024L * 1024 * 1024)
        if (tenthsOfGb > 0) append(" · 预算 ${tenthsOfGb / 10}.${tenthsOfGb % 10}GB")
    }
}

/** One-line summary of a CPU calibration result. */
private fun calibrationSummary(obj: JSONObject): String {
    fun rate(key: String): String {
        val value = obj.optDouble(key, 0.0)
        return if (value > 0) String.format(Locale.US, "%.1f", value) else "?"
    }
    return "解码 ${rate("decode_tokens_per_sec")} tok/s · " +
        "预填 ${rate("prefill_tokens_per_sec")} tok/s · " +
        "${obj.optInt("n_threads")} 线程 / 批 ${obj.optInt("n_threads_batch")}"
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
private fun GroupHeader(
    label: String,
    manual: Boolean,
    showMode: Boolean,
    onManualChange: (Boolean) -> Unit,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Text(
            label,
            style = MaterialTheme.typography.labelLarge,
            color = MaterialTheme.colorScheme.primary,
            modifier = Modifier.weight(1f),
        )
        if (showMode) {
            FilterChip(
                selected = manual,
                onClick = { onManualChange(!manual) },
                label = { Text(if (manual) "用户指定" else "自动") },
            )
        }
    }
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
