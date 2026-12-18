package com.framecorder.app.ui.common

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import androidx.core.content.ContextCompat

val MEDIA_PERMISSIONS = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
    listOf(Manifest.permission.READ_MEDIA_VIDEO, Manifest.permission.READ_MEDIA_IMAGES)
} else {
    listOf(Manifest.permission.READ_EXTERNAL_STORAGE)
}

const val MEDIA_PERMISSION_WHY = "so it skips files it already saved"

private fun Context.has(permission: String) = ContextCompat.checkSelfPermission(this, permission) == PackageManager.PERMISSION_GRANTED

fun Context.missingMediaPermissions(): List<String> {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && has(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED)) {
        return emptyList()
    }
    val missing = MEDIA_PERMISSIONS.filterNot { has(it) }
    return if (missing.isNotEmpty() && Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
        missing + Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED
    } else missing
}

/** Whether it may post notifications. Before Android 13 it always may. */
fun Context.canNotify(): Boolean =
    Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU || has(Manifest.permission.POST_NOTIFICATIONS)

fun Context.firstAsk(): List<String> = buildList {
    addAll(missingMediaPermissions())
    if (!canNotify()) add(Manifest.permission.POST_NOTIFICATIONS)
}
