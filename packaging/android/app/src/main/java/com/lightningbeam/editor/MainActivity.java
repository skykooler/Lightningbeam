package com.lightningbeam.editor;

import android.Manifest;
import android.app.Activity;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.graphics.Bitmap;
import android.graphics.ColorSpace;
import android.graphics.ImageDecoder;
import android.hardware.camera2.CameraAccessException;
import android.net.Uri;
import android.os.Bundle;
import android.provider.DocumentsContract;
import android.provider.OpenableColumns;
import android.util.SparseArray;
import android.view.HapticFeedbackConstants;
import androidx.activity.OnBackPressedCallback;
import androidx.browser.customtabs.CustomTabsIntent;
import com.google.androidgamesdk.GameActivity;
import com.google.androidgamesdk.gametextinput.State;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;

/**
 * Almost everything is in the native library, which starts at android_main in main.rs. This is what it needs
 * Android's Java libraries for: other apps' screens, files and clipboards, permissions and the camera.
 */
public class MainActivity extends GameActivity {
    static {
        System.loadLibrary("lightningbeam");
    }

    @Override
    protected void onCreate(Bundle state) {
        camera = new CameraFeed(this); // before the native library starts
        super.onCreate(state);
        // Otherwise the whole app gets lighter when a real keyboard is used
        mSurfaceView.setDefaultFocusHighlightEnabled(false);
        // Going back, which is easily done by accident when drawing near the edge, would close the app
        getOnBackPressedDispatcher().addCallback(this, new OnBackPressedCallback(true) {
            @Override
            public void handleOnBackPressed() {
                moveTaskToBack(true);
            }
        });
    }

    // In file_dialog/android.rs. `id` is the request that it gave us.

    /** Where to put a file with this name, or null if it's not wanted any more */
    private static native String destination(int id, String name);
    /** `total` is negative if it isn't known. False if the copy should stop. */
    private static native boolean progress(int id, long done, long total);
    /** `path` is null if there's no file, and `error` too if that's because the person cancelled */
    private static native void finished(int id, String path, String error);

    /** In system/android.rs: the on-screen keyboard changed the text */
    private static native void typed();

    @Override
    public void stateChanged(State state, boolean dismissed) {
        super.stateChanged(state, dismissed);
        typed();
    }

    /** The files that saveCopy is asking about. For the UI thread. */
    private final SparseArray<String> copying = new SparseArray<>();

    /** Choose a file. One in our own folder is opened there if `ownFolder`, and otherwise it's copied. */
    void openFile(int id, String types, boolean ownFolder) {
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE);
        String[] all = types.split(" ");
        intent.setType(all.length == 1 ? all[0] : "*/*").putExtra(Intent.EXTRA_MIME_TYPES, all);
        if (ownFolder) {
            intent.putExtra(DocumentsContract.EXTRA_INITIAL_URI, ProjectsProvider.uri(ProjectsProvider.ROOT));
        }
        // One that's opened there isn't copied, so the result has to know
        runOnUiThread(() -> {
            copying.put(id, ownFolder ? "" : null);
            show(id, intent);
        });
    }

    /** Choose where to put a copy of one of our files */
    void saveCopy(int id, String path) {
        File file = new File(path);
        Intent intent = new Intent(Intent.ACTION_CREATE_DOCUMENT)
            .addCategory(Intent.CATEGORY_OPENABLE)
            .setType(ProjectsProvider.type(file))
            .putExtra(Intent.EXTRA_TITLE, file.getName());
        runOnUiThread(() -> {
            copying.put(id, path);
            show(id, intent);
        });
    }

    private void show(int id, Intent intent) {
        try {
            startActivityForResult(intent, id);
        } catch (ActivityNotFoundException e) {
            finished(id, null, "This device has no app for choosing files.");
        }
    }

    /** Send one of the files in our Documents folder to another app */
    void share(String path) {
        File file = new File(path);
        Uri uri = ProjectsProvider.uri(ProjectsProvider.id(this, file));
        Intent intent = new Intent(Intent.ACTION_SEND)
            .setType(ProjectsProvider.type(file))
            .putExtra(Intent.EXTRA_STREAM, uri)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        intent.setClipData(ClipData.newRawUri(file.getName(), uri));
        runOnUiThread(() -> startActivity(Intent.createChooser(intent, null)));
    }

    @Override
    protected void onActivityResult(int id, int result, Intent data) {
        super.onActivityResult(id, result, data);
        if (copying.indexOfKey(id) < 0) {
            return;
        }
        String copied = copying.get(id);
        copying.remove(id);
        Uri uri = result == Activity.RESULT_OK && data != null ? data.getData() : null;
        if (uri == null) {
            finished(id, null, null);
            return;
        }
        // It may have to be downloaded first
        new Thread(() -> {
            try {
                String path;
                if (copied != null && !copied.isEmpty()) {
                    path = export(id, copied, uri);
                } else if (copied != null && ProjectsProvider.AUTHORITY.equals(uri.getAuthority())) {
                    path = ProjectsProvider.file(this, DocumentsContract.getDocumentId(uri)).getPath();
                } else {
                    path = fetch(id, uri);
                }
                finished(id, path, null);
            } catch (Exception e) {
                String message = e.getMessage();
                finished(id, null, message == null ? e.toString() : message);
            }
        }, "file copy").start();
    }

    /** Copy a file from another app. Null if that was cancelled. */
    private String fetch(int id, Uri uri) throws IOException {
        progress(id, 0, -1);
        String name = "Untitled";
        long size = -1;
        String[] columns = {OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE};
        try (Cursor cursor = getContentResolver().query(uri, columns, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                name = cursor.isNull(0) ? name : cursor.getString(0);
                size = cursor.isNull(1) ? -1 : cursor.getLong(1);
            }
        }
        String type = getContentResolver().getType(uri);
        if (type != null && name.indexOf('.') < 0) {
            String extension = android.webkit.MimeTypeMap.getSingleton().getExtensionFromMimeType(type);
            name = extension == null ? name : name + "." + extension;
        }

        // Only given its own name once it's all there
        File part = new File(getFilesDir(), "tmp/incoming-" + id);
        try {
            try (InputStream in = getContentResolver().openInputStream(uri)) {
                if (in == null) {
                    throw new IOException("The app that has the file didn't open it.");
                }
                try (OutputStream out = new FileOutputStream(part)) {
                    if (!copy(id, in, out, size)) {
                        return null;
                    }
                }
            }
            if ("image/heic".equals(type) || "image/heif".equals(type)) {
                toJpeg(part);
                name = name.replaceFirst("\\.[^.]*$", "") + ".jpg";
            }
            String path = destination(id, name);
            if (path == null) {
                return null;
            }
            if (!part.renameTo(new File(path))) {
                throw new IOException("The file couldn't be stored.");
            }
            return path;
        } finally {
            part.delete();
        }
    }

    /** Copy one of our files to another app. Null if that was cancelled. */
    private String export(int id, String path, Uri uri) throws IOException {
        File file = new File(path);
        boolean done = false;
        try (InputStream in = new FileInputStream(file);
             OutputStream out = getContentResolver().openOutputStream(uri, "wt")) {
            if (out == null) {
                throw new IOException("The file couldn't be created there.");
            }
            done = copy(id, in, out, file.length());
        } finally {
            if (!done) {
                try {
                    DocumentsContract.deleteDocument(getContentResolver(), uri);
                } catch (Exception e) {
                    // Then an incomplete one stays there
                }
            }
        }
        return done ? path : null;
    }

    private static boolean copy(int id, InputStream in, OutputStream out, long total) throws IOException {
        byte[] buffer = new byte[1 << 20];
        long done = 0;
        for (int count; (count = in.read(buffer)) >= 0; ) {
            out.write(buffer, 0, count);
            done += count;
            if (!progress(id, done, total)) {
                return false;
            }
        }
        return true;
    }

    /** Phones take photos in formats that Android can read but Lightningbeam can't */
    private static void toJpeg(File file) throws IOException {
        // This also turns it the right way up
        Bitmap photo = ImageDecoder.decodeBitmap(ImageDecoder.createSource(file), (decoder, info, source) -> {
            decoder.setAllocator(ImageDecoder.ALLOCATOR_SOFTWARE);
            decoder.setTargetColorSpace(ColorSpace.get(ColorSpace.Named.SRGB));
        });
        try (OutputStream out = new FileOutputStream(file)) {
            if (!photo.compress(Bitmap.CompressFormat.JPEG, 95, out)) {
                throw new IOException("The photo couldn't be converted.");
            }
        }
    }

    // Permissions, for android.rs in lightningbeam-core

    private static final String[] PERMISSIONS = {Manifest.permission.RECORD_AUDIO, Manifest.permission.CAMERA};
    private static native void answered(int permission, boolean refused);

    boolean allowed(int permission) {
        return checkSelfPermission(PERMISSIONS[permission]) == PackageManager.PERMISSION_GRANTED;
    }

    void ask(int permission) {
        runOnUiThread(() -> requestPermissions(new String[] {PERMISSIONS[permission]}, permission));
    }

    @Override
    public void onRequestPermissionsResult(int permission, String[] names, int[] results) {
        super.onRequestPermissionsResult(permission, names, results);
        if (permission >= 0 && permission < PERMISSIONS.length) {
            // Nothing if the question was interrupted
            answered(permission, results.length > 0 && results[0] != PackageManager.PERMISSION_GRANTED);
        }
    }

    // The clipboard, for clipboard_platform.rs in lightningbeam-core

    void copy(String types, byte[][] datas) throws IOException {
        ClipboardProvider.copy(this, types, datas);
    }

    byte[] copied(String type) throws IOException {
        return ClipboardProvider.copied(this, type);
    }

    boolean canPasteText() {
        return ClipboardProvider.hasText(this);
    }

    byte[] copiedImage(int[] size) throws IOException {
        return ClipboardProvider.copiedImage(this, size);
    }

    // The camera, for webcam/android.rs in lightningbeam-core

    private CameraFeed camera;

    String cameras() throws CameraAccessException {
        return camera.list();
    }

    void openCamera(String id) {
        camera.open(id);
    }

    void closeCamera() {
        camera.close();
    }

    /** In system/android.rs */
    private static native void onScreen(boolean shown);

    /**
     * A short vibration: 0 when a long press picks something up, 1 when a drag snaps to the next place,
     * 2 when a gesture runs into a limit. Follows the system's touch vibration setting.
     */
    void haptic(int kind) {
        int feedback = kind == 0 ? HapticFeedbackConstants.LONG_PRESS
                : kind == 1 ? HapticFeedbackConstants.CLOCK_TICK
                : HapticFeedbackConstants.CONTEXT_CLICK;
        runOnUiThread(() -> getWindow().getDecorView().performHapticFeedback(feedback));
    }

    @Override
    protected void onStart() {
        super.onStart();
        onScreen(true);
        camera.setOnScreen(true);
    }

    @Override
    protected void onStop() {
        super.onStop();
        onScreen(false);
        camera.setOnScreen(false);
    }

    // Websites, for system/android.rs

    void openLink(String url) {
        runOnUiThread(() -> {
            try {
                openInBrowser(url);
            } catch (ActivityNotFoundException e) {
                // There's no browser
            }
        });
    }

    /** Over the app, if the person's browser can do that */
    private void openInBrowser(String url) {
        new CustomTabsIntent.Builder().build().launchUrl(this, Uri.parse(url));
    }

    // For signing in, showPage and hidePage

    /** The page can't be shown */
    private static native void pageFailed();

    /** It may have been closed or minimized since, which Android doesn't tell us */
    private boolean pageOpen;

    void showPage(String url) {
        runOnUiThread(() -> {
            pageOpen = true;
            try {
                openInBrowser(url);
            } catch (ActivityNotFoundException e) {
                pageOpen = false;
                pageFailed();
            }
        });
    }

    void hidePage() {
        runOnUiThread(() -> {
            if (pageOpen) {
                pageOpen = false;
                // Closes what's on top of us, and brings the app back if it's somewhere else
                startActivity(new Intent(this, MainActivity.class)
                    .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP | Intent.FLAG_ACTIVITY_SINGLE_TOP));
            }
        });
    }
}
