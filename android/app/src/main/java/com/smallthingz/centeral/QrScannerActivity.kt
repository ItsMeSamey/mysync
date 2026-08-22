package com.smallthingz.centeral

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.view.Gravity
import android.view.ViewGroup
import android.widget.Button
import android.widget.FrameLayout
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.core.content.ContextCompat
import de.markusfisch.android.zxingcpp.ZxingCpp
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/** Embedded FOSS QR scanner using the same CameraX + ZXing-C++ stack as Binary Eye. */
class QrScannerActivity : ComponentActivity() {
    private lateinit var previewView: PreviewView
    private val analyzerExecutor = Executors.newSingleThreadExecutor()
    private val resultDelivered = AtomicBoolean(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        previewView = PreviewView(this).apply {
            implementationMode = PreviewView.ImplementationMode.COMPATIBLE
            scaleType = PreviewView.ScaleType.FILL_CENTER
        }
        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            addView(
                previewView,
                FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.MATCH_PARENT,
                ),
            )
            addView(
                TextView(context).apply {
                    text = "Scan a Centeral device code"
                    setTextColor(Color.WHITE)
                    textSize = 16f
                    gravity = Gravity.CENTER
                    setPadding(32, 18, 32, 18)
                    setBackgroundColor(0x99000000.toInt())
                },
                FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP,
                ),
            )
            addView(
                Button(context).apply {
                    text = "Cancel"
                    setOnClickListener { finish() }
                },
                FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL,
                ).apply { bottomMargin = 32 },
            )
        }
        setContentView(root)
        ensureCameraPermission()
    }

    override fun onDestroy() {
        analyzerExecutor.shutdownNow()
        super.onDestroy()
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != CAMERA_REQUEST) return
        if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
            startCamera()
        } else {
            failScanner("Camera permission is required")
        }
    }

    private fun ensureCameraPermission() {
        if (hasCameraPermission()) {
            startCamera()
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            requestPermissions(arrayOf(Manifest.permission.CAMERA), CAMERA_REQUEST)
        }
    }

    private fun hasCameraPermission(): Boolean =
        Build.VERSION.SDK_INT < Build.VERSION_CODES.M ||
            checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

    private fun startCamera() {
        val providerFuture = ProcessCameraProvider.getInstance(this)
        providerFuture.addListener({
            if (isDestroyed) return@addListener
            val provider = runCatching { providerFuture.get() }.getOrElse {
                failScanner("Camera could not be opened")
                return@addListener
            }
            val preview = Preview.Builder().build().also {
                it.surfaceProvider = previewView.surfaceProvider
            }
            val analysis = ImageAnalysis.Builder()
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .build()
            val options = ZxingCpp.ReaderOptions(
                formats = setOf(ZxingCpp.BarcodeFormat.QRCode),
                tryHarder = true,
                tryRotate = true,
                tryInvert = true,
            )
            analysis.setAnalyzer(analyzerExecutor) { image ->
                try {
                    if (resultDelivered.get()) return@setAnalyzer
                    val plane = image.planes.firstOrNull() ?: return@setAnalyzer
                    val result = ZxingCpp.readYBuffer(
                        plane.buffer,
                        plane.rowStride,
                        Rect(0, 0, image.width, image.height),
                        image.imageInfo.rotationDegrees,
                        options,
                    )?.firstOrNull()
                    if (result != null && resultDelivered.compareAndSet(false, true)) {
                        runOnUiThread {
                            setResult(RESULT_OK, Intent().putExtra(EXTRA_RESULT, result.text))
                            finish()
                        }
                    }
                } finally {
                    image.close()
                }
            }
            runCatching {
                provider.unbindAll()
                provider.bindToLifecycle(this, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
            }.onFailure { failScanner("Camera could not be opened") }
        }, ContextCompat.getMainExecutor(this))
    }

    private fun failScanner(message: String) {
        runOnUiThread {
            setResult(RESULT_CANCELED, Intent().putExtra(EXTRA_ERROR, message))
            finish()
        }
    }

    companion object {
        const val EXTRA_RESULT = "centeral.qr.result"
        const val EXTRA_ERROR = "centeral.qr.error"
        private const val CAMERA_REQUEST = 4201
    }
}
