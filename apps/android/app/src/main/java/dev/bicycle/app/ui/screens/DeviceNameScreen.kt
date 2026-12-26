package dev.bicycle.app.ui.screens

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
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.PhoneAndroid
import androidx.compose.material.icons.filled.RestartAlt
import androidx.compose.material.icons.filled.Save
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.permissions.PermissionActions
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.worker.WorkerService

/** 设备名称: customize the node label displayed in the PC console. */
@Composable
fun DeviceNameScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val store = remember { PairingStore(context) }
    val defaultModelName = remember { DeviceInfo.defaultName() }
    var name by rememberSaveable { mutableStateOf(store.clientName) }
    var savedName by remember { mutableStateOf(store.clientName) }

    fun saveNow() {
        val trimmed = name.trim()
        if (trimmed.isEmpty() || trimmed == savedName) return
        store.clientName = trimmed
        name = trimmed
        savedName = trimmed
        if (WorkerService.running) PermissionActions.restartService(context)
        UiMessages.show("设备名称已更新为「$trimmed」")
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
            title = "节点显示名称",
            subtitle = "用于在 PC 控制台「设备」列表与概览面板中区分多台手机",
            icon = Icons.Filled.PhoneAndroid,
        ) {
            InfoRow("硬件型号", defaultModelName)
            InfoRow("稳定节点 ID", store.deviceId.take(18) + "…", mono = true)

            OutlinedTextField(
                value = name,
                onValueChange = { name = it },
                singleLine = true,
                isError = name.isBlank(),
                label = { Text("在 PC 控制台显示的名称") },
                placeholder = { Text(defaultModelName) },
                trailingIcon = {
                    if (name.isNotEmpty()) {
                        IconButton(onClick = { name = "" }) {
                            Icon(Icons.Filled.Close, contentDescription = "清空")
                        }
                    }
                },
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done),
                keyboardActions = KeyboardActions(onDone = { saveNow() }),
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth(),
            )

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                OutlinedButton(
                    onClick = { name = defaultModelName },
                    enabled = name != defaultModelName,
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.RestartAlt, contentDescription = null)
                    Spacer(Modifier.width(4.dp))
                    Text("使用机型名")
                }
                Button(
                    onClick = { saveNow() },
                    enabled = name.trim() != savedName && name.isNotBlank(),
                    modifier = Modifier.weight(1f).height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.Save, contentDescription = null)
                    Spacer(Modifier.width(6.dp))
                    Text("保存并上报")
                }
            }
        }
    }
}
