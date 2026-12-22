package dev.bicycle.app.ui.scan

import android.Manifest
import android.animation.ValueAnimator
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ImageFormat
import android.graphics.LinearGradient
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Shader
import android.graphics.SurfaceTexture
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.media.ImageReader
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.Surface
import android.view.TextureView
import android.view.View
import android.view.WindowInsets
import android.view.animation.LinearInterpolator
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.NotFoundException
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Full-screen QR scanner (Camera2 preview + zxing decoding) styled with the
 * Bicycle brand gradient viewfinder and safe-area window insets.
 */
class QrScannerActivity : Activity() {
    companion object {
        const val EXTRA_QR = "qr"
        private const val TAG = "QrScanner"
        private const val REQUEST_CAMERA = 10
    }

    private lateinit var textureView: TextureView
    private var overlayView: ViewfinderOverlay? = null
    private var cameraDevice: CameraDevice? = null
    private var captureSession: CameraCaptureSession? = null
    private var imageReader: ImageReader? = null
    private var backgroundThread: HandlerThread? = null
    private var backgroundHandler: Handler? = null
    private var captureWidth = 1280
    private var captureHeight = 720
    private var cameraId: String? = null
    private var torchOn = false
    private var torchButton: TextView? = null

    private val decoding = AtomicBoolean(false)
    private val reader = QRCodeReader()
    private val hints = mapOf<DecodeHintType, Any>(
        DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE),
        DecodeHintType.TRY_HARDER to true,
    )

    @Volatile
    private var delivered = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
        }

        textureView = TextureView(this).apply {
            surfaceTextureListener = surfaceListener
        }
        val viewfinder = ViewfinderOverlay(this).also { overlayView = it }

        val topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(16), dp(16), dp(16), dp(12))

            val close = pillButton("✕ 返回").apply {
                contentDescription = "返回"
                setOnClickListener { finish() }
            }
            val titleBox = LinearLayout(this@QrScannerActivity).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(dp(14), 0, 0, 0)
                addView(
                    TextView(this@QrScannerActivity).apply {
                        text = "扫描配对二维码"
                        setTextColor(Color.WHITE)
                        textSize = 16.5f
                        typeface = Typeface.DEFAULT_BOLD
                        setShadowLayer(4f, 0f, 1f, 0xAA000000.toInt())
                    },
                )
                addView(
                    TextView(this@QrScannerActivity).apply {
                        text = "PC 控制台 →「设备」页 → 配对二维码"
                        setTextColor(0xCCFFFFFF.toInt())
                        textSize = 12.5f
                        setShadowLayer(4f, 0f, 1f, 0xAA000000.toInt())
                    },
                )
            }
            addView(close)
            addView(titleBox)
        }

        val bottomBar = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(dp(24), dp(12), dp(24), dp(36))

            val hint = TextView(this@QrScannerActivity).apply {
                text = "将二维码置于取景框内即可自动识别并连接"
                setTextColor(0xDDFFFFFF.toInt())
                textSize = 13.5f
                gravity = Gravity.CENTER
                setPadding(0, 0, 0, dp(16))
                setShadowLayer(4f, 0f, 1f, 0xAA000000.toInt())
            }
            val torch = pillButton("开启手电筒").apply {
                contentDescription = "切换手电筒"
                setOnClickListener { toggleTorch() }
            }
            torchButton = torch
            addView(hint)
            addView(torch)
        }

        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            addView(
                textureView,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.MATCH_PARENT,
                ),
            )
            addView(
                viewfinder,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.MATCH_PARENT,
                ),
            )
            addView(
                topBar,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP,
                ),
            )
            addView(
                bottomBar,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.BOTTOM,
                ),
            )

            setOnApplyWindowInsetsListener { _, insets ->
                val (topInset, bottomInset) = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    val bars = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
                    bars.top to bars.bottom
                } else {
                    @Suppress("DEPRECATION")
                    insets.systemWindowInsetTop to insets.systemWindowInsetBottom
                }
                topBar.setPadding(dp(16), dp(14) + topInset, dp(16), dp(12))
                bottomBar.setPadding(dp(24), dp(12), dp(24), dp(28) + bottomInset)
                insets
            }
        }
        setContentView(root)
        startBackgroundThread()

        if (checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(Manifest.permission.CAMERA), REQUEST_CAMERA)
        }
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).roundToInt()

    private fun pillButton(label: String, active: Boolean = false): TextView = TextView(this).apply {
        text = label
        setTextColor(Color.WHITE)
        textSize = 14f
        typeface = Typeface.DEFAULT_BOLD
        gravity = Gravity.CENTER
        setPadding(dp(18), dp(10), dp(18), dp(10))
        background = pillDrawable(active)
    }

    private fun pillDrawable(active: Boolean) = GradientDrawable().apply {
        setColor(if (active) 0xCC4263EB.toInt() else 0xAA111622.toInt())
        cornerRadius = dp(24).toFloat()
        setStroke(dp(1), if (active) 0xFF7C8CFF.toInt() else 0x55FFFFFF)
    }

    private val surfaceListener = object : TextureView.SurfaceTextureListener {
        override fun onSurfaceTextureAvailable(surface: SurfaceTexture, width: Int, height: Int) {
            if (hasCameraPermission()) {
                openCamera()
            }
        }

        override fun onSurfaceTextureSizeChanged(surface: SurfaceTexture, width: Int, height: Int) {}

        override fun onSurfaceTextureDestroyed(surface: SurfaceTexture): Boolean {
            closeCamera()
            return true
        }

        override fun onSurfaceTextureUpdated(surface: SurfaceTexture) {}
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != REQUEST_CAMERA) return
        if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
            if (textureView.isAvailable) openCamera()
        } else {
            Log.w(TAG, "camera permission denied")
            Toast.makeText(this, "需要相机权限才能扫描配对二维码", Toast.LENGTH_SHORT).show()
            finish()
        }
    }

    private fun hasCameraPermission(): Boolean =
        checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

    private fun startBackgroundThread() {
        backgroundThread = HandlerThread("qr-camera").also { it.start() }
        backgroundHandler = Handler(backgroundThread!!.looper)
    }

    private fun stopBackgroundThread() {
        backgroundThread?.quitSafely()
        runCatching { backgroundThread?.join() }
        backgroundThread = null
        backgroundHandler = null
    }

    private fun openCamera() {
        if (cameraDevice != null) return
        val manager = getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val cameraId = manager.cameraIdList.firstOrNull { id ->
            manager.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING) ==
                CameraCharacteristics.LENS_FACING_BACK
        } ?: manager.cameraIdList.firstOrNull()

        if (cameraId == null) {
            Log.w(TAG, "no camera available")
            Toast.makeText(this, "没有可用的相机", Toast.LENGTH_SHORT).show()
            finish()
            return
        }
        this.cameraId = cameraId

        val characteristics = manager.getCameraCharacteristics(cameraId)
        val streamMap = characteristics.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
        val sizes = streamMap?.getOutputSizes(ImageFormat.YUV_420_888).orEmpty()
        sizes
            .filter { it.width <= 1280 && it.height <= 720 }
            .maxByOrNull { it.width * it.height }
            ?.let {
                captureWidth = it.width
                captureHeight = it.height
            }

        if (!hasCameraPermission()) return
        manager.openCamera(cameraId, deviceCallback, backgroundHandler)
    }

    private val deviceCallback = object : CameraDevice.StateCallback() {
        override fun onOpened(camera: CameraDevice) {
            cameraDevice = camera
            startPreview(camera)
        }

        override fun onDisconnected(camera: CameraDevice) {
            camera.close()
            cameraDevice = null
        }

        override fun onError(camera: CameraDevice, error: Int) {
            Log.e(TAG, "camera error $error")
            camera.close()
            cameraDevice = null
        }
    }

    private fun startPreview(camera: CameraDevice) {
        val texture = textureView.surfaceTexture ?: return
        texture.setDefaultBufferSize(captureWidth, captureHeight)
        val previewSurface = Surface(texture)

        val reader = ImageReader
            .newInstance(captureWidth, captureHeight, ImageFormat.YUV_420_888, 2)
            .apply {
                setOnImageAvailableListener({ source ->
                    val image = source.acquireLatestImage() ?: return@setOnImageAvailableListener
                    try {
                        decode(image.planes[0].buffer, image.width, image.height, image.planes[0].rowStride)
                    } finally {
                        image.close()
                    }
                }, backgroundHandler)
            }
        imageReader = reader

        val request = camera.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW).apply {
            addTarget(previewSurface)
            addTarget(reader.surface)
            set(
                android.hardware.camera2.CaptureRequest.CONTROL_AF_MODE,
                android.hardware.camera2.CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_PICTURE,
            )
        }

        camera.createCaptureSession(
            listOf(previewSurface, reader.surface),
            object : CameraCaptureSession.StateCallback() {
                override fun onConfigured(session: CameraCaptureSession) {
                    if (cameraDevice == null) return
                    captureSession = session
                    runCatching {
                        session.setRepeatingRequest(request.build(), null, backgroundHandler)
                    }.onFailure { Log.e(TAG, "preview failed", it) }
                }

                override fun onConfigureFailed(session: CameraCaptureSession) {
                    Log.e(TAG, "capture session failed")
                }
            },
            backgroundHandler,
        )
    }

    private fun decode(buffer: java.nio.ByteBuffer, width: Int, height: Int, rowStride: Int) {
        if (delivered || !decoding.compareAndSet(false, true)) return
        try {
            val raw = ByteArray(buffer.remaining())
            buffer.get(raw)
            val luminance = ByteArray(width * height)
            for (y in 0 until height) {
                val src = y * rowStride
                val copy = minOf(width, raw.size - src)
                if (copy > 0) {
                    System.arraycopy(raw, src, luminance, y * width, copy)
                }
            }
            val source = PlanarYUVLuminanceSource(
                luminance, width, height, 0, 0, width, height, false,
            )
            val result = reader.decode(BinaryBitmap(HybridBinarizer(source)), hints)
            delivered = true
            runOnUiThread {
                textureView.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
                setResult(RESULT_OK, Intent().putExtra(EXTRA_QR, result.text))
                finish()
            }
        } catch (_: NotFoundException) {
            // Keep scanning.
        } catch (err: Exception) {
            Log.w(TAG, "decode failed", err)
        } finally {
            decoding.set(false)
        }
    }

    private fun toggleTorch() {
        val id = cameraId
        if (id == null) {
            Toast.makeText(this, "相机尚未就绪", Toast.LENGTH_SHORT).show()
            return
        }
        val manager = getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val next = !torchOn
        runCatching { manager.setTorchMode(id, next) }
            .onSuccess {
                torchOn = next
                torchButton?.apply {
                    text = if (next) "关闭手电筒" else "开启手电筒"
                    background = pillDrawable(next)
                }
            }
            .onFailure {
                Toast.makeText(this, "此设备不支持手电筒", Toast.LENGTH_SHORT).show()
            }
    }

    private fun closeCamera() {
        captureSession?.close()
        captureSession = null
        cameraDevice?.close()
        cameraDevice = null
        imageReader?.close()
        imageReader = null
    }

    override fun onDestroy() {
        overlayView?.stopAnimation()
        if (torchOn) {
            val id = cameraId
            if (id != null) {
                val manager = getSystemService(Context.CAMERA_SERVICE) as CameraManager
                runCatching { manager.setTorchMode(id, false) }
            }
        }
        closeCamera()
        stopBackgroundThread()
        super.onDestroy()
    }
}

/**
 * Camera overlay with dimmed surround, Bicycle brand gradient corner brackets
 * (#5B8CFF -> #3ECF8E), and a smooth sweeping scan line.
 */
private class ViewfinderOverlay(context: Context) : View(context) {
    private val dim = Paint().apply { color = 0xA6080B12.toInt() }
    private val frameBorder = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = 0x33FFFFFF
        style = Paint.Style.STROKE
        strokeWidth = dp(1f)
    }
    private val bracket = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = dp(3.5f)
        strokeCap = Paint.Cap.ROUND
    }
    private val scanLine = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = dp(2.2f)
        strokeCap = Paint.Cap.ROUND
    }
    private val frame = RectF()
    private var scanProgress = 0f

    private val animator = ValueAnimator.ofFloat(0f, 1f).apply {
        duration = 2200L
        repeatCount = ValueAnimator.INFINITE
        repeatMode = ValueAnimator.REVERSE
        interpolator = LinearInterpolator()
        addUpdateListener {
            scanProgress = it.animatedValue as Float
            postInvalidateOnAnimation()
        }
    }

    private fun dp(value: Float): Float = value * resources.displayMetrics.density

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (!animator.isStarted) animator.start()
    }

    override fun onDetachedFromWindow() {
        stopAnimation()
        super.onDetachedFromWindow()
    }

    fun stopAnimation() {
        if (animator.isRunning) animator.cancel()
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        val size = min(w, h) * 0.68f
        val left = (w - size) / 2f
        val top = (h - size) / 2f
        frame.set(left, top, left + size, top + size)

        val brandGradient = LinearGradient(
            frame.left,
            frame.top,
            frame.right,
            frame.bottom,
            0xFF5B8CFF.toInt(),
            0xFF3ECF8E.toInt(),
            Shader.TileMode.CLAMP,
        )
        bracket.shader = brandGradient
        scanLine.shader = LinearGradient(
            frame.left,
            0f,
            frame.right,
            0f,
            intArrayOf(0x005B8CFF, 0xEE5B8CFF.toInt(), 0xEE3ECF8E.toInt(), 0x003ECF8E),
            floatArrayOf(0f, 0.25f, 0.75f, 1f),
            Shader.TileMode.CLAMP,
        )
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        if (frame.isEmpty) return
        val w = width.toFloat()
        val h = height.toFloat()

        canvas.drawRect(0f, 0f, w, frame.top, dim)
        canvas.drawRect(0f, frame.bottom, w, h, dim)
        canvas.drawRect(0f, frame.top, frame.left, frame.bottom, dim)
        canvas.drawRect(frame.right, frame.top, w, frame.bottom, dim)

        canvas.drawRect(frame, frameBorder)

        val len = dp(28f)
        val corners = listOf(
            Triple(frame.left, frame.top, 1f to 1f),
            Triple(frame.right, frame.top, -1f to 1f),
            Triple(frame.left, frame.bottom, 1f to -1f),
            Triple(frame.right, frame.bottom, -1f to -1f),
        )
        for ((x, y, dir) in corners) {
            val (dx, dy) = dir
            canvas.drawLine(x, y, x + dx * len, y, bracket)
            canvas.drawLine(x, y, x, y + dy * len, bracket)
        }

        val inset = dp(12f)
        val scanY = frame.top + inset + (frame.height() - inset * 2f) * scanProgress
        canvas.drawLine(frame.left + inset, scanY, frame.right - inset, scanY, scanLine)
    }
}
