package com.lightningbeam.editor;

import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.content.res.AssetFileDescriptor;
import android.database.Cursor;
import android.graphics.Bitmap;
import android.graphics.ColorSpace;
import android.graphics.ImageDecoder;
import android.net.Uri;
import android.os.Bundle;
import android.os.CancellationSignal;
import android.os.ParcelFileDescriptor;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.List;

/**
 * The clipboard, for clipboard_platform.rs in lightningbeam-core. Android's only has room for text, so anything
 * else stays in a file in each format, and this gives them to the apps that it's pasted in.
 */
public class ClipboardProvider extends ContentProvider {
    private static final String AUTHORITY = "com.lightningbeam.editor.clipboard";
    private static final String TEXT = ClipDescription.MIMETYPE_TEXT_PLAIN;

    private static ClipboardManager clipboard(Context context) {
        return (ClipboardManager) context.getSystemService(Context.CLIPBOARD_SERVICE);
    }

    private static File folder(Context context) {
        return new File(context.getCacheDir(), "clipboard");
    }

    /** Files are named after their type, and folders after when they were copied */
    private static File file(Context context, Uri uri, String type) {
        return new File(new File(folder(context), new File(uri.getPath()).getName()), type.replace('/', ' '));
    }

    /** `types` are MIME types with spaces in between */
    static void copy(Context context, String types, byte[][] datas) throws IOException {
        String[] all = types.split(" ");
        if (all.length == 1 && all[0].equals(TEXT)) {
            String text = new String(datas[0], StandardCharsets.UTF_8);
            clipboard(context).setPrimaryClip(ClipData.newPlainText(null, text));
            return;
        }
        File[] old = folder(context).listFiles();
        Uri uri = Uri.parse("content://" + AUTHORITY + "/" + System.nanoTime());
        for (int i = 0; i < all.length; i++) {
            File file = file(context, uri, all[i]);
            file.getParentFile().mkdirs();
            Files.write(file.toPath(), datas[i]);
        }
        clipboard(context).setPrimaryClip(new ClipData(null, all, new ClipData.Item(uri)));
        for (File folder : old == null ? new File[0] : old) {
            for (File file : folder.listFiles()) {
                file.delete();
            }
            folder.delete();
        }
    }

    /** Null if there's nothing. Android tells the person when we take something that another app copied. */
    private static Uri copiedUri(Context context) {
        ClipData clip = clipboard(context).getPrimaryClip();
        return clip == null || clip.getItemCount() == 0 ? null : clip.getItemAt(0).getUri();
    }

    private static boolean has(Context context, String type) {
        ClipDescription about = clipboard(context).getPrimaryClipDescription();
        return about != null && about.hasMimeType(type);
    }

    static boolean hasText(Context context) {
        return has(context, "text/*");
    }

    /** What we copied in this format, or text that any app copied. Null if there's none. */
    static byte[] copied(Context context, String type) throws IOException {
        if (type.equals(TEXT)) {
            ClipData clip = hasText(context) ? clipboard(context).getPrimaryClip() : null;
            CharSequence text = clip == null || clip.getItemCount() == 0 ? null : clip.getItemAt(0).coerceToText(context);
            return text == null ? null : text.toString().getBytes(StandardCharsets.UTF_8);
        }
        Uri uri = has(context, type) ? copiedUri(context) : null;
        if (uri == null || !AUTHORITY.equals(uri.getAuthority())) {
            return null;
        }
        File file = file(context, uri, type);
        return file.exists() ? Files.readAllBytes(file.toPath()) : null;
    }

    /** The premultiplied RGBA pixels of a picture that any app copied, and its `size`. Null if there's none. */
    static byte[] copiedImage(Context context, int[] size) throws IOException {
        Uri uri = has(context, "image/*") ? copiedUri(context) : null;
        if (uri == null) {
            return null;
        }
        ImageDecoder.Source source = ImageDecoder.createSource(context.getContentResolver(), uri);
        Bitmap image = ImageDecoder.decodeBitmap(source, (decoder, info, from) -> {
            decoder.setAllocator(ImageDecoder.ALLOCATOR_SOFTWARE);
            decoder.setTargetColorSpace(ColorSpace.get(ColorSpace.Named.SRGB));
        });
        if (image.getConfig() != Bitmap.Config.ARGB_8888) {
            image = image.copy(Bitmap.Config.ARGB_8888, false);
        }
        size[0] = image.getWidth();
        size[1] = image.getHeight();
        byte[] pixels = new byte[image.getByteCount()];
        image.copyPixelsToBuffer(ByteBuffer.wrap(pixels));
        return pixels;
    }

    private List<String> types(Uri uri, String filter) {
        List<String> types = new ArrayList<>();
        File[] files = file(getContext(), uri, "").listFiles();
        for (File file : files == null ? new File[0] : files) {
            String type = file.getName().replace(' ', '/');
            if (ClipDescription.compareMimeTypes(type, filter)) {
                // Other apps can't use our own format, so it goes last
                types.add(type.startsWith("application/") ? types.size() : 0, type);
            }
        }
        return types;
    }

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public String getType(Uri uri) {
        List<String> types = types(uri, "*/*");
        return types.isEmpty() ? null : types.get(0);
    }

    @Override
    public String[] getStreamTypes(Uri uri, String filter) {
        List<String> types = types(uri, filter);
        return types.isEmpty() ? null : types.toArray(new String[0]);
    }

    private ParcelFileDescriptor open(Uri uri, String filter) throws FileNotFoundException {
        List<String> types = types(uri, filter);
        if (types.isEmpty()) {
            throw new FileNotFoundException("It isn't on the clipboard any more.");
        }
        return ParcelFileDescriptor.open(file(getContext(), uri, types.get(0)), ParcelFileDescriptor.MODE_READ_ONLY);
    }

    @Override
    public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        if (!mode.equals("r")) {
            throw new SecurityException("The clipboard is read-only.");
        }
        return open(uri, "*/*");
    }

    @Override
    public AssetFileDescriptor openTypedAssetFile(Uri uri, String filter, Bundle options, CancellationSignal signal)
            throws FileNotFoundException {
        return new AssetFileDescriptor(open(uri, filter), 0, AssetFileDescriptor.UNKNOWN_LENGTH);
    }

    @Override
    public Cursor query(Uri uri, String[] columns, String where, String[] values, String order) {
        return null;
    }

    @Override
    public Uri insert(Uri uri, ContentValues values) {
        return null;
    }

    @Override
    public int update(Uri uri, ContentValues values, String where, String[] args) {
        return 0;
    }

    @Override
    public int delete(Uri uri, String where, String[] args) {
        return 0;
    }
}
