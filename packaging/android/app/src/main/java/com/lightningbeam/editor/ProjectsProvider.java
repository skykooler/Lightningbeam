package com.lightningbeam.editor;

import android.content.Context;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.CancellationSignal;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.provider.DocumentsProvider;
import android.webkit.MimeTypeMap;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.util.LinkedList;

/**
 * Shows our Documents folder, with projects and exports, in Android's Files app and file pickers. Files can be
 * read and deleted there, but not changed, as projects are databases that we may have open.
 */
public class ProjectsProvider extends DocumentsProvider {
    static final String AUTHORITY = "com.lightningbeam.editor.documents";
    /** The ID of the folder itself. The others are paths within it, after this. */
    static final String ROOT = "/";

    private static final String ROOT_ID = "projects";

    private static final String[] ROOT_COLUMNS = {
        Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_ICON, Root.COLUMN_FLAGS,
    };
    private static final String[] DOCUMENT_COLUMNS = {
        Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
        Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS,
    };

    static Uri uri(String id) {
        return DocumentsContract.buildDocumentUri(AUTHORITY, id);
    }

    private static File folder(Context context) {
        File folder = new File(context.getFilesDir(), "Documents"); // as in file_dialog/android.rs
        folder.mkdirs();
        try {
            return folder.getCanonicalFile(); // Android has links to it from other places
        } catch (IOException e) {
            return folder;
        }
    }

    static File file(Context context, String id) throws FileNotFoundException {
        try {
            File folder = folder(context);
            File file = new File(folder, id).getCanonicalFile();
            if (file.exists() && file.toPath().startsWith(folder.toPath())) {
                return file;
            }
        } catch (IOException e) {
            // Not found either
        }
        throw new FileNotFoundException("There's no " + id);
    }

    static String id(Context context, File file) {
        try {
            file = file.getCanonicalFile();
        } catch (IOException e) {
            // Then it's not one that we have
        }
        return ROOT + folder(context).toPath().relativize(file.toPath());
    }

    static String type(File file) {
        if (file.isDirectory()) {
            return Document.MIME_TYPE_DIR;
        }
        String name = file.getName();
        String extension = name.substring(name.lastIndexOf('.') + 1).toLowerCase(java.util.Locale.ROOT);
        String type = MimeTypeMap.getSingleton().getMimeTypeFromExtension(extension);
        return type == null ? "application/octet-stream" : type;
    }

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public Cursor queryRoots(String[] projection) {
        MatrixCursor roots = new MatrixCursor(projection == null ? ROOT_COLUMNS : projection);
        roots.newRow()
            .add(Root.COLUMN_ROOT_ID, ROOT_ID)
            .add(Root.COLUMN_DOCUMENT_ID, ROOT)
            .add(Root.COLUMN_TITLE, "Lightningbeam")
            .add(Root.COLUMN_ICON, R.mipmap.icon)
            .add(Root.COLUMN_FLAGS, Root.FLAG_LOCAL_ONLY | Root.FLAG_SUPPORTS_IS_CHILD);
        return roots;
    }

    private void add(MatrixCursor documents, File file, String id) {
        boolean root = id.equals(ROOT);
        documents.newRow()
            .add(Document.COLUMN_DOCUMENT_ID, id)
            .add(Document.COLUMN_DISPLAY_NAME, root ? "Lightningbeam" : file.getName())
            .add(Document.COLUMN_MIME_TYPE, type(file))
            .add(Document.COLUMN_SIZE, file.isDirectory() ? null : file.length())
            .add(Document.COLUMN_LAST_MODIFIED, file.lastModified())
            .add(Document.COLUMN_FLAGS, file.isDirectory() ? 0 : Document.FLAG_SUPPORTS_DELETE);
    }

    @Override
    public Cursor queryDocument(String id, String[] projection) throws FileNotFoundException {
        MatrixCursor documents = new MatrixCursor(projection == null ? DOCUMENT_COLUMNS : projection);
        add(documents, file(getContext(), id), id);
        return documents;
    }

    @Override
    public Cursor queryChildDocuments(String id, String[] projection, String order) throws FileNotFoundException {
        MatrixCursor documents = new MatrixCursor(projection == null ? DOCUMENT_COLUMNS : projection);
        File[] files = file(getContext(), id).listFiles();
        for (File file : files == null ? new File[0] : files) {
            // Those belong to a project that's open
            if (!file.isHidden() && !file.getName().matches(".*-(wal|shm|journal)")) {
                add(documents, file, id(getContext(), file));
            }
        }
        return documents;
    }

    @Override
    public boolean isChildDocument(String parent, String id) {
        return id.startsWith(parent.equals(ROOT) ? ROOT : parent + "/");
    }

    /** File pickers need this to start in one of our folders */
    @Override
    public DocumentsContract.Path findDocumentPath(String parent, String id) throws FileNotFoundException {
        LinkedList<String> path = new LinkedList<>();
        String top = parent == null ? ROOT : parent;
        for (String next = id; !next.equals(top); next = next.substring(0, Math.max(next.lastIndexOf('/'), 1))) {
            if (next.equals(ROOT)) {
                throw new FileNotFoundException(id + " isn't in " + top);
            }
            path.addFirst(next);
        }
        path.addFirst(top);
        return new DocumentsContract.Path(parent == null ? ROOT_ID : null, path);
    }

    @Override
    public ParcelFileDescriptor openDocument(String id, String mode, CancellationSignal signal)
            throws FileNotFoundException {
        if (!mode.equals("r")) {
            throw new FileNotFoundException("Lightningbeam's files can't be changed by other apps");
        }
        return ParcelFileDescriptor.open(file(getContext(), id), ParcelFileDescriptor.MODE_READ_ONLY);
    }

    @Override
    public void deleteDocument(String id) throws FileNotFoundException {
        File file = file(getContext(), id);
        if (file.isDirectory() || !file.delete()) {
            throw new FileNotFoundException("Couldn't delete " + id);
        }
    }
}
