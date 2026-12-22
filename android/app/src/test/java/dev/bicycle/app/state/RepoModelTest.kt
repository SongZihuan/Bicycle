package dev.bicycle.app.state

import org.junit.Assert.assertEquals
import org.junit.Test

class RepoModelTest {
    @Test
    fun labelsKnownSourceKinds() {
        assertEquals("局域网", ModelSourceInfo("lan", "http://pc:8080/m.gguf", 0).label)
        assertEquals("HuggingFace", ModelSourceInfo("hf", "https://example.com/m.gguf", 1).label)
        assertEquals("本地", ModelSourceInfo("local", "D:/models/m.gguf", 2).label)
    }

    @Test
    fun keepsUnknownSourceKindsReadable() {
        assertEquals("s3", ModelSourceInfo("s3", "s3://bucket/m.gguf", 0).label)
    }
}
