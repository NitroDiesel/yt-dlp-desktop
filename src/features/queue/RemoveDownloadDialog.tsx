import { useEffect, useMemo, useState } from "react";
import { useShallow } from "zustand/react/shallow";
import { AlertCircle } from "lucide-react";
import { useAppStore, type PendingRemoval } from "../../app/store";
import { isRunning, jobTitle, removalSelection, removableFiles } from "../../lib/jobs";
import { trashName } from "../../lib/platform";
import { useModalDialog } from "../../lib/useModalDialog";

function plural(count: number, one: string, many: string) {
  return `${count} ${count === 1 ? one : many}`;
}

/**
 * Asks before removing downloads from the list, and whether their finished files
 * go too. Files go to the Recycle Bin or Trash, so a wrong choice can be undone there.
 * The list can change while it is open: downloads that start meanwhile are left out.
 */
export function RemoveDownloadDialog({ removal }: { removal: PendingRemoval }) {
  const { jobIds } = removal;
  const { queue, history } = useAppStore(
    useShallow((state) => ({ queue: state.queue, history: state.history })),
  );
  const { jobs, started, files, kept } = useMemo(() => {
    const { jobs: listed } = removalSelection(queue, history, jobIds);
    const jobs = listed.filter((job) => !isRunning(job.status));
    const { files, kept } = removableFiles(jobs, queue, history);
    return { jobs, started: listed.length - jobs.length, files: files.length, kept };
  }, [queue, history, jobIds]);
  const active = removal.skipped + started;
  const removeJobs = useAppStore((state) => state.removeJobs);
  const cancelRemove = useAppStore((state) => state.cancelRemove);
  const dialogRef = useModalDialog();
  const [deleteFiles, setDeleteFiles] = useState(false);
  const [removing, setRemoving] = useState(false);
  const [error, setError] = useState<string>();

  // Nothing left to ask about. removeJobs says so when that is because they started.
  useEffect(() => {
    if (jobs.length > 0 || removing) return;
    cancelRemove();
    void removeJobs(jobIds);
  }, [jobs.length, removing, jobIds, cancelRemove, removeJobs]);

  if (jobs.length === 0) return null;

  const single = jobs.length === 1 ? jobs[0] : undefined;
  const keptPlaylists = jobs.some(
    (job) => job.request.isPlaylist && job.status === "completed",
  );

  async function confirm() {
    setRemoving(true);
    setError(undefined);
    try {
      await removeJobs(jobIds, deleteFiles);
    } catch (reason) {
      setError(String(reason));
      setRemoving(false);
    }
  }

  return (
    <dialog
      ref={dialogRef}
      className="task-dialog confirm-dialog"
      aria-labelledby="remove-download-title"
      aria-describedby="remove-download-question"
      onCancel={(event) => {
        event.preventDefault();
        if (!removing) cancelRemove();
      }}
      onClose={() => {
        // The browser can close a dialog on a second Escape without asking.
        if (removing) dialogRef.current?.showModal();
        else cancelRemove();
      }}
    >
      <header className="task-dialog__header">
        <h2 id="remove-download-title">
          {single ? "Remove download" : `Remove ${jobs.length} downloads`}
        </h2>
      </header>
      <div className="task-dialog__body">
        <p id="remove-download-question">
          {single ? (
            <>
              Remove <strong>{jobTitle(single)}</strong> from the list?
            </>
          ) : (
            `Remove ${jobs.length} downloads from the list?`
          )}
          {active > 0 && ` ${plural(active, "active download stays", "active downloads stay")}.`}
        </p>
        {kept > 0 && (
          <p>
            {single
              ? "Its file stays, because another download in the list uses it."
              : kept === 1
                ? "1 file stays, because another download in the list uses it."
                : `${kept} files stay, because other downloads in the list use them.`}
          </p>
        )}
        {files > 0 && (
          <label className="confirm-dialog__option">
            <input
              type="checkbox"
              checked={deleteFiles}
              disabled={removing}
              onChange={(event) => setDeleteFiles(event.target.checked)}
            />
            <span>
              {single ? "Also delete the file" : `Also delete ${plural(files, "file", "files")}`}
              <small title={single?.outputPath}>
                {files === 1 ? "It goes" : "They go"} to the {trashName}, where you can
                restore {files === 1 ? "it" : "them"}.
                {keptPlaylists && " Playlist files stay in their folders."}
              </small>
            </span>
          </label>
        )}
      </div>
      <footer className="task-dialog__footer">
        {error && (
          <p className="task-dialog__error" role="alert">
            <AlertCircle aria-hidden="true" />
            <span>{error}</span>
          </p>
        )}
        <button
          type="button"
          className="button button--outline"
          disabled={removing}
          onClick={cancelRemove}
        >
          Cancel
        </button>
        <button
          type="button"
          className="button button--primary"
          autoFocus
          disabled={removing}
          onClick={() => void confirm()}
        >
          {deleteFiles && files > 0
            ? single
              ? "Remove and delete file"
              : `Remove and delete ${plural(files, "file", "files")}`
            : "Remove"}
        </button>
      </footer>
    </dialog>
  );
}
