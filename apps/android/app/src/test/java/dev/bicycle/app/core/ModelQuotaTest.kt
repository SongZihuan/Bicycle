package dev.bicycle.app.core

import org.junit.Assert.assertEquals
import org.junit.Test

class ModelQuotaTest {
    private val gb = 1024L * 1024 * 1024

    @Test
    fun caps_at_the_configured_size() {
        assertEquals(AppConfig.MODEL_QUOTA_BYTES, ModelQuota.effective(512 * gb))
    }

    @Test
    fun leaves_the_reserve_free() {
        assertEquals(6 * gb, ModelQuota.effective(16 * gb))
    }

    @Test
    fun never_goes_negative() {
        assertEquals(0, ModelQuota.effective(1 * gb))
    }

    @Test
    fun reserve_boundary_is_zero() {
        assertEquals(0, ModelQuota.effective(10 * gb))
    }
}
