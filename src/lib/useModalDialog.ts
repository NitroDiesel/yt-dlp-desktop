import { useEffect, useRef, useState } from "react";

/**
 * Opens a native modal dialog on mount. React removes the element without closing
 * it, so the browser never returns focus; this hands it back to what opened it.
 */
export function useModalDialog() {
  const dialogRef = useRef<HTMLDialogElement>(null);
  // Read while rendering: by the time effects run, focus can be inside the dialog.
  const [opener] = useState(() => document.activeElement);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
    return () => {
      if (opener instanceof HTMLElement && opener.isConnected)
        opener.focus({ preventScroll: true });
    };
  }, [opener]);

  return dialogRef;
}
