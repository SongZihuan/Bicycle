package dev.bicycle.app.ui.screens

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.PhoneAndroid
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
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
import androidx.compose.ui.unit.dp
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.worker.WorkerService

/** 设备名称: the name shown in the PC console and pairing lists. */
@Composable
fun DeviceNameScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val store = remember { PairingStore(context) }
    var name by rememberSaveable { mutableStateOf(store.clientName) }
    var savedName by remember { mutableStateOf(store.clientName) }

    Column(
        modifier = modifier
            .fillMaxSize()
            .imePadding()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        SectionCard("名称", icon = Icons.Filled.PhoneAndroid) {
            Text(
                "PC 控制台与配对列表里显示这台手机的名称。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            OutlinedTextField(
                value = name,
                onValueChange = { name = it },
                singleLine = true,
                isError = name.isBlank(),
                label = { Text("在 PC 上显示的名称") },
                modifier = Modifier.fillMaxWidth(),
            )
            Button(
                onClick = {
                    store.clientName = name.trim()
                    name = store.clientName
                    savedName = store.clientName
                    if (WorkerService.running) WorkerService.restart(context)
                    UiMessages.show("已保存")
                },
                enabled = name.trim() != savedName && name.isNotBlank(),
            ) { Text("保存名称") }
        }
    }
}
