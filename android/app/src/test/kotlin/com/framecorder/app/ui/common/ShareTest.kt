package com.framecorder.app.ui.common

import com.framecorder.core.Clip
import org.junit.Assert.assertEquals
import org.junit.Test

class ShareTest {
    @Test
    fun picturesStayImagesWhenSharedAlongsideVideos() {
        val shot = Clip("frame/s-a", "frame", "s-a", "a.png", "screenshot", 512, 1, null, "content://media/images/1", 2)
        val clip = shot.copy(id = "c-a", name = "a.mp4", kind = "clip")
        val recording = shot.copy(id = "r-b", name = "b.mkv", kind = "recording")

        assertEquals("image/png", mediaMime(shot.name))
        assertEquals("video/mp4", mediaMime(clip.name))
        assertEquals("video/x-matroska", mediaMime(recording.name))
        assertEquals("screenshot", what(listOf(shot)))
        assertEquals("2 files", what(listOf(shot, clip)))
        assertEquals("2 videos", what(listOf(clip, recording)))
    }
}
