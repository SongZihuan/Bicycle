package dev.bicycle.app.state

import org.junit.Assert.assertEquals
import org.junit.Test

class DeleteModelResultTest {
    @Test
    fun successMessage() {
        assertEquals("模型已删除", DeleteModelResult(ok = true).userMessage)
    }

    @Test
    fun mapsKnownFailureCodesToActionableText() {
        assertEquals(
            "模型正在使用中，请先卸载或切换到其他模型后再删除",
            DeleteModelResult(ok = false, code = "model_active").userMessage,
        )
        assertEquals(
            "模型正在同步中，请等待同步结束后再删除",
            DeleteModelResult(ok = false, code = "model_syncing").userMessage,
        )
        assertEquals(
            "当前没有可用的模型存储",
            DeleteModelResult(ok = false, code = "no_store").userMessage,
        )
        assertEquals(
            "推理服务未运行，无法删除模型",
            DeleteModelResult(ok = false, code = "not_running").userMessage,
        )
        assertEquals("模型标识无效", DeleteModelResult(ok = false, code = "invalid_id").userMessage)
    }

    @Test
    fun fallsBackToRustMessageOrGenericText() {
        assertEquals(
            "删除模型文件失败：denied",
            DeleteModelResult(ok = false, code = "io_error", message = "denied").userMessage,
        )
        assertEquals(
            "something broke",
            DeleteModelResult(ok = false, code = "internal", message = "something broke").userMessage,
        )
        assertEquals("删除模型失败", DeleteModelResult(ok = false).userMessage)
    }
}
