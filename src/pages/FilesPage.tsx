import { ChevronLeft, Download, FolderOpen, LockKeyhole, RotateCcw, SearchX } from 'lucide-react';
import { useCallback, useEffect, useState } from 'react';
import { FileGrid } from '@/components/files/FileGrid';
import { FileList } from '@/components/files/FileList';
import { FilePreview } from '@/components/files/FilePreview';
import { FileSidebar } from '@/components/files/FileSidebar';
import { FileToolbar, type FileView } from '@/components/files/FileToolbar';
import {
  ROOT_FOLDER_ID,
  formatCount,
  getBreadcrumbs,
  getFileEntry,
  getFolderChildren,
  getFolderStats,
  searchFileEntries,
} from '@/components/files/file-utils';
import { Badge, DemoBadge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { EmptyState } from '@/components/ui/EmptyState';
import { PageHeader } from '@/components/ui/PageHeader';
import { DEMO_FILES, STARTER_FOLDER_ID } from '@/data/files';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import { sharedBackend } from '@/core/backend';
import type { ArtifactSnapshot, ConversationSnapshot } from '@/core/backend/types';
import type { FileEntry } from '@/types';

export function FilesPage({ embedded = false }: { embedded?: boolean }) {
  const { t, tr, locale } = useI18n();
  const [currentFolderId, setCurrentFolderId] = useState(STARTER_FOLDER_ID);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [view, setView] = useState<FileView>('list');

  // OSS-3.7: the real artifacts the Core holds, grouped by the conversation that
  // produced them.
  //
  // These are the files Aether actually wrote — the same bytes the Chat page can
  // download — as opposed to the seeded tree below, which is illustrative. They
  // are read once on mount; the browser tree is unrelated state and keeps
  // working when the read fails.
  const [artifacts, setArtifacts] = useState<
    { conversation: ConversationSnapshot; items: ArtifactSnapshot[] }[]
  >([]);
  const [artifactsLoading, setArtifactsLoading] = useState(true);
  const [artifactsError, setArtifactsError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    void (async () => {
      try {
        const backend = await sharedBackend();
        if (!backend.conversations) {
          if (active) setArtifactsLoading(false);
          return;
        }
        const page = await backend.conversations();
        const groups = await Promise.all(
          page.items.map(async (conversation) => ({
            conversation,
            items: backend.conversationArtifacts
              ? await backend.conversationArtifacts(conversation.conversation_id)
              : [],
          })),
        );
        if (active) setArtifacts(groups.filter((group) => group.items.length > 0));
      } catch {
        if (active) setArtifactsError(t('files.artifacts.unavailable'));
      } finally {
        if (active) setArtifactsLoading(false);
      }
    })();
    return () => {
      active = false;
    };
    // `t` intentionally omitted: this reads once on mount.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const downloadArtifact = useCallback(
    async (artifact: ArtifactSnapshot) => {
      try {
        const backend = await sharedBackend();
        if (!backend.downloadArtifact) return;
        const { bytes } = await backend.downloadArtifact(artifact.artifact_id);
        const url = URL.createObjectURL(new Blob([bytes], { type: artifact.media_type }));
        const anchor = document.createElement('a');
        anchor.href = url;
        anchor.download = artifact.filename;
        anchor.click();
        URL.revokeObjectURL(url);
      } catch {
        setArtifactsError(t('files.artifacts.downloadFailed'));
      }
    },
    [t],
  );

  const currentFolder =
    getFileEntry(currentFolderId) ?? getFileEntry(ROOT_FOLDER_ID) ?? DEMO_FILES[0];
  const selectedEntry = getFileEntry(selectedId) ?? null;
  const parentFolder = getFileEntry(currentFolder.parentId);
  const trimmedQuery = query.trim();
  const searching = trimmedQuery.length > 0;
  const entries: FileEntry[] = searching
    ? searchFileEntries(trimmedQuery, locale).map((match) => match.entry)
    : getFolderChildren(currentFolder.id, locale);
  const breadcrumbs = getBreadcrumbs(currentFolder.id);
  const folderStats = getFolderStats(currentFolder.id);

  const navigateTo = (folderId: string, selectId: string | null = null) => {
    const folder = getFileEntry(folderId);
    if (!folder || folder.type !== 'folder') return;
    setCurrentFolderId(folder.id);
    setSelectedId(selectId);
    setQuery('');
  };

  const handleSelect = (entry: FileEntry) => {
    setSelectedId(entry.id);
  };

  const handleQueryChange = (value: string) => {
    setQuery(value);
    // Leaving search returns to the folder, where a search-only selection would be stale.
    if (!value.trim()) setSelectedId(null);
  };

  const handleOpenFolder = (entry: FileEntry) => {
    navigateTo(entry.id);
  };

  const handleReveal = (entry: FileEntry) => {
    if (!entry.parentId) return;
    setCurrentFolderId(entry.parentId);
    setSelectedId(entry.id);
    setQuery('');
  };

  const handleBack = () => {
    if (parentFolder) navigateTo(parentFolder.id);
  };

  const resetSearch = () => {
    setQuery('');
    setSelectedId(null);
  };

  return (
    <div
      data-testid="files-page"
      className={cn(
        'aether-scroll h-full overflow-y-auto page-pad',
        embedded ? 'pb-4 pt-4' : 'pb-7 pt-7',
      )}
    >
      <div
        className={cn(
          'flex h-full flex-col',
          embedded ? 'min-h-0' : 'min-h-[520px]',
        )}
      >
        {!embedded && (
          <PageHeader
            className="shrink-0"
            eyebrow={t('files.eyebrow')}
            title={t('files.title')}
            description={t('files.description')}
            actions={
              <div className="flex items-center gap-2">
                <Badge tone="neutral" className="hidden sm:inline-flex">
                  <LockKeyhole className="size-2.5" aria-hidden="true" />
                  {t('common.localOnly')}
                </Badge>
                <DemoBadge />
              </div>
            }
          />
        )}

        {/* OSS-3.7: what Aether actually produced, before the seeded tree. */}
        <section
          aria-label={t('files.artifacts.title')}
          data-testid="files-artifacts"
          className={cn(
            'shrink-0 rounded-[20px] border border-line/[0.075] bg-surface/45 p-3.5 backdrop-blur-sm',
            embedded ? 'mt-3' : 'mt-4',
          )}
        >
          <div className="flex items-baseline justify-between gap-3">
            <h2 className="text-[12px] font-semibold text-ink">{t('files.artifacts.title')}</h2>
            <p className="text-[10px] text-muted">{t('files.artifacts.description')}</p>
          </div>
          {artifactsError !== null && (
            <p className="mt-2 text-[10.5px] text-warning" data-testid="files-artifacts-error">
              {artifactsError}
            </p>
          )}
          {artifactsLoading ? (
            <p className="mt-2 text-[10.5px] text-muted">{t('files.artifacts.loading')}</p>
          ) : artifacts.length === 0 && artifactsError === null ? (
            <p
              className="mt-2 text-[10.5px] text-muted"
              data-testid="files-artifacts-empty"
            >
              {t('files.artifacts.empty')}
            </p>
          ) : (
            <div className="mt-2 space-y-2">
              {artifacts.map((group) => (
                <div key={group.conversation.conversation_id}>
                  <p className="truncate text-[10px] font-medium text-muted">
                    {group.conversation.title || t('files.artifacts.untitled')}
                  </p>
                  <ul className="mt-1 flex flex-wrap gap-1.5">
                    {group.items.map((item) => (
                      <li key={item.artifact_id}>
                        <button
                          type="button"
                          onClick={() => void downloadArtifact(item)}
                          data-testid={`files-artifact-${item.artifact_id}`}
                          className="flex items-center gap-1.5 rounded-[10px] border border-line/[0.09] bg-surface px-2 py-1 text-[10.5px] text-ink-2 transition-colors hover:border-accent/30 hover:text-ink"
                          title={t('files.artifacts.download', { name: item.filename })}
                        >
                          <Download className="size-3 shrink-0" strokeWidth={1.9} aria-hidden />
                          <span className="max-w-[180px] truncate">{item.filename}</span>
                          <span className="text-muted">
                            {item.size_bytes < 1024
                              ? `${item.size_bytes} B`
                              : `${Math.round(item.size_bytes / 1024)} KB`}
                          </span>
                        </button>
                      </li>
                    ))}
                  </ul>
                </div>
              ))}
            </div>
          )}
        </section>

        <section
          aria-label={t('files.browser')}
          data-testid="files-browser"
          className={cn(
            'flex min-h-0 flex-1 overflow-hidden rounded-[22px] border border-line/[0.075] bg-surface/45 shadow-[0_24px_48px_-40px_rgb(var(--shadow-tint)/0.5)] backdrop-blur-sm',
            embedded ? 'mt-0' : 'mt-4',
          )}
        >
          <FileSidebar
            currentFolderId={currentFolder.id}
            selectedId={selectedId}
            onNavigate={navigateTo}
          />

          <div className="flex min-w-0 flex-1 flex-col">
            <FileToolbar
              crumbs={breadcrumbs}
              canGoBack={Boolean(parentFolder)}
              itemCount={entries.length}
              searching={searching}
              query={query}
              view={view}
              onBack={handleBack}
              onCrumbClick={(folderId) => navigateTo(folderId)}
              onQueryChange={handleQueryChange}
              onViewChange={setView}
            />

            <div className="flex min-h-0 flex-1">
              <div className="flex min-w-0 flex-1 flex-col">
                <div className="aether-scroll min-h-0 flex-1 overflow-y-auto">
                  {entries.length === 0 ? (
                    searching ? (
                      <div className="p-4" data-testid="files-search-empty">
                        <EmptyState
                          icon={SearchX}
                          title={t('files.empty.search.title', { query: trimmedQuery })}
                          description={t('files.empty.search.description')}
                          action={
                            <Button
                              size="sm"
                              variant="secondary"
                              data-testid="files-reset-search"
                              leadingIcon={<RotateCcw className="size-3.5" />}
                              onClick={resetSearch}
                            >
                              {t('files.empty.search.action')}
                            </Button>
                          }
                        />
                      </div>
                    ) : (
                      <div className="p-4" data-testid="files-folder-empty">
                        <EmptyState
                          icon={FolderOpen}
                          title={t('files.empty.folder.title')}
                          description={t('files.empty.folder.description')}
                          action={
                            parentFolder ? (
                              <Button
                                size="sm"
                                variant="secondary"
                                leadingIcon={<ChevronLeft className="size-3.5" />}
                                onClick={handleBack}
                              >
                                {t('files.empty.folder.action')}
                              </Button>
                            ) : undefined
                          }
                        />
                      </div>
                    )
                  ) : view === 'list' ? (
                    <FileList
                      entries={entries}
                      mode={searching ? 'search' : 'browse'}
                      query={trimmedQuery}
                      selectedId={selectedId}
                      onSelect={handleSelect}
                      onOpenFolder={handleOpenFolder}
                    />
                  ) : (
                    <FileGrid
                      entries={entries}
                      mode={searching ? 'search' : 'browse'}
                      selectedId={selectedId}
                      onSelect={handleSelect}
                      onOpenFolder={handleOpenFolder}
                    />
                  )}
                </div>

                <div className="flex h-[30px] shrink-0 items-center justify-between gap-3 border-t border-line/[0.05] px-3 text-[9.5px] leading-none text-muted">
                  <span className="flex min-w-0 items-center gap-1.5">
                    <LockKeyhole className="size-2.5 shrink-0" aria-hidden="true" />
                    <span className="truncate">{t('files.footer.localOnly')}</span>
                  </span>
                  <span className="shrink-0 tabular-nums text-muted/85">
                    {searching
                      ? t(
                          entries.length === 1
                            ? 'files.footer.search.one'
                            : 'files.footer.search.other',
                          { count: entries.length },
                        )
                      : t('files.footer.stats', {
                          folders: formatCount(
                            t,
                            folderStats.folders,
                            'files.count.folder.one',
                            'files.count.folder.other',
                          ),
                          files: formatCount(
                            t,
                            folderStats.files,
                            'files.count.file.one',
                            'files.count.file.other',
                          ),
                        })}
                  </span>
                </div>
              </div>

              <FilePreview
                currentFolder={currentFolder}
                selectedEntry={selectedEntry}
                searching={searching}
                onOpenFolder={(folderId) => navigateTo(folderId)}
                onRevealFile={handleReveal}
                onSelectFile={handleSelect}
                onClearSelection={() => setSelectedId(null)}
              />
            </div>
          </div>
        </section>

        <p className="sr-only" aria-live="polite">
          {searching
            ? t(
                entries.length === 1 ? 'files.sr.search.one' : 'files.sr.search.other',
                { count: entries.length, query: trimmedQuery },
              )
            : t(entries.length === 1 ? 'files.sr.folder.one' : 'files.sr.folder.other', {
                folder: tr(currentFolder.name),
                count: entries.length,
              })}
        </p>
      </div>
    </div>
  );
}
