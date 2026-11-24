package com.smallthingz.centeral

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Rect
import android.os.Bundle
import android.view.Gravity
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.doOnAttach
import de.markusfisch.android.zxingcpp.ZxingCpp
import java.util.concurrent.Executors
import kotlin.math.roundToInt

/** Embedded FOSS QR scanner using the same CameraX + ZXing-C++ stack as Binary Eye. */
class QrScannerActivity : ComponentActivity() {
    private lateinit var previewView: PreviewView
    private val analyzerExecutor = Executors.newSingleThreadExecutor()
    private val results = ScannerResultOwner(
        dispatch = { action -> runOnUiThread { action() } },
        isCurrent = { !isFinishing && !isDestroyed },
    )
    private val cameraPermission = registerForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        if (granted) {
            startCamera()
        } else {
            val settingsRequired = !shouldShowRequestPermissionRationale(Manifest.permission.CAMERA)
            failScanner(
                if (settingsRequired) "Allow Camera in settings or enter the pairing code."
                else "Camera permission is required to scan. You can enter the pairing code instead.",
                cameraSettingsRequired = settingsRequired,
            )
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        fun dp(value: Int) = (value * resources.displayMetrics.density).roundToInt()
        previewView = PreviewView(this).apply {
            implementationMode = PreviewView.ImplementationMode.COMPATIBLE
            scaleType = PreviewView.ScaleType.FILL_CENTER
        }
        val controls = FrameLayout(this)
        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            addView(
                previewView,
                FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.MATCH_PARENT,
                ),
            )
            controls.addView(
                TextView(context).apply {
                    setText(R.string.scanner_instruction)
                    setTextColor(Color.WHITE)
                    textSize = 16f
                    gravity = Gravity.CENTER
                    setPadding(dp(32), dp(18), dp(32), dp(18))
                    setBackgroundColor(0x99000000.toInt())
                },
                FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP,
                ),
            )
            controls.addView(
                Button(context).apply {
                    setText(R.string.scanner_cancel)
                    setOnClickListener { finish() }
                },
                FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL,
                ).apply { bottomMargin = dp(32) },
            )
            addView(
                controls,
                FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.MATCH_PARENT,
                ),
            )
        }
        ViewCompat.setOnApplyWindowInsetsListener(root) { _, insets ->
            val safe = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or
                    WindowInsetsCompat.Type.mandatorySystemGestures(),
            )
            controls.setPadding(safe.left, safe.top, safe.right, safe.bottom)
            insets
        }
        root.doOnAttach { ViewCompat.requestApplyInsets(it) }
        setContentView(root)
        ensureCameraPermission()
    }

    override fun finish() {
        results.close()
        super.finish()
    }

    override fun onDestroy() {
        results.close()
        analyzerExecutor.shutdownNow()
        super.onDestroy()
    }

    private fun ensureCameraPermission() {
        if (hasCameraPermission()) {
            startCamera()
        } else {
            cameraPermission.launch(Manifest.permission.CAMERA)
        }
    }

    private fun hasCameraPermission(): Boolean =
        ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED

    private fun startCamera() {
        if (isFinishing || isDestroyed || !results.accepting) return
        val providerFuture = ProcessCameraProvider.getInstance(this)
        providerFuture.addListener({
            if (isFinishing || isDestroyed || !results.accepting) return@addListener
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
                    if (!results.accepting) return@setAnalyzer
                    val plane = image.planes.firstOrNull() ?: return@setAnalyzer
                    val result = ZxingCpp.readYBuffer(
                        plane.buffer,
                        plane.rowStride,
                        Rect(0, 0, image.width, image.height),
                        image.imageInfo.rotationDegrees,
                        options,
                    )?.firstOrNull()
                    if (result != null) {
                        completeScanner(RESULT_OK, Intent().putExtra(EXTRA_RESULT, result.text))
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

    private fun completeScanner(resultCode: Int, resultData: Intent) {
        results.submit {
            setResult(resultCode, resultData)
            finish()
        }
    }

    private fun failScanner(message: String, cameraSettingsRequired: Boolean = false) {
        completeScanner(
            RESULT_CANCELED,
            Intent().putExtra(EXTRA_ERROR, message)
                .putExtra(EXTRA_CAMERA_SETTINGS_REQUIRED, cameraSettingsRequired),
        )
    }

    companion object {
        const val EXTRA_RESULT = "centeral.qr.result"
        const val EXTRA_ERROR = "centeral.qr.error"
        const val EXTRA_CAMERA_SETTINGS_REQUIRED = "centeral.qr.camera_settings_required"
        private const val CAMERA_REQUEST = 4201
    }
}
