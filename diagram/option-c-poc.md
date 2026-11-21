# Option C PoC architecture (what was actually built and exercised)

    rusqlite::Connection::open(path)                 [harness/src/bin/identity.rs]
              |
              v
    sqlite3_open_v2  ->  openDatabase  ->  sqlite3BtreeOpen  ->  pager open
              |
              v
    winOpen(vfs, path, sqlite3_file*, flags, out)    [patched: sqlite3.c]
              |   osCreateFileW -> HANDLE h (SQLite owns it)
              |   GetFileInformationByHandleEx(h, FileIdInfo)        -> volume + FILE_ID_128
              |   GetFileInformationByHandleEx(h, FileBasicInfo)     -> attributes/directory
              |   GetFileInformationByHandleEx(h, FileAttributeTagInfo) -> reparse tag
              |   winIsDir()                                          -> directory reject
              |   role = flags & 0x0FFF00
              v
    pFile->h = h ; pFile->aetherPocId = { ...evidence... , role, generation=0 }
              |
              v
    Connection established. Harness reads back:
      sqlite3_file_control(db,"main",SQLITE_FCNTL_FILE_POINTER,&fd)   [unpatched public API]
      + reported sizeof(winFile) / field offsets (PoC-only stubs)
      + one narrow unsafe read of the live os-file buffer
              |
              v
    Assertions: identity == SQLite-owned handle identity for THIS connection.

    NOT IMPLEMENTED IN THIS PoC (still open):
      - close receipt / aggregate finalization
      - xClose / xShmUnmap observability
      - close_v2 zombie publication
      - connection/file association registry
      - WriterLock quarantine harness
