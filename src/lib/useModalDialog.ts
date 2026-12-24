import { useEffect, useRef, useState, type RefObject } from "react";

/**
 * Opens a native modal dialog on mount. React removes the element without closing
 * it, so the browser never returns focus; this hands it back to what opened it.
 */
export function useModalDialog(initialFocus?: RefObject<HTMLElement | null>) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  // Read while rendering: by the time effects run, focus can be inside the dialog.
  const [opener] = useState(() => document.activeElement);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
    // WebKitGTK focuses the first button when showModal runs after React's autoFocus.
    initialFocus?.current?.focus({ preventScroll: true });
    return () => {
      if (opener instanceof HTMLElement && opener.isConnected)
        opener.focus({ preventScroll: true });
    };
  }, [initialFocus, opener]);

  return dialogRef;
}
