import { DesktopCommandIds, normalizeWitCodeEndpointOrigin } from "@witcode/shared";
import { useEffect, useState } from "react";
import { Button } from "@/components/ui/button.js";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog.js";
import { Input } from "@/components/ui/input.js";
import { usePlatform } from "@/hooks/usePlatform.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";

/** Local, fail-closed validation mirroring Rust `set_witcode_endpoint_origin_in_dir`. */
export function validateEndpointOrigin(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password) return null;
    if (parsed.search || parsed.hash) return null;
    if (parsed.pathname !== "" && parsed.pathname !== "/") return null;
    return normalizeWitCodeEndpointOrigin(trimmed);
  } catch {
    return null;
  }
}

export function WitCodeEndpointDialog({
  open,
  onOpenChange,
  currentOrigin,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  currentOrigin?: string;
}) {
  const { intl } = useWitCodeIntl();
  const platform = usePlatform();
  const [value, setValue] = useState(currentOrigin ?? "");
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (open) {
      setValue(currentOrigin ?? "");
      setError(null);
    }
  }, [open, currentOrigin]);

  const handleSave = async () => {
    const origin = validateEndpointOrigin(value);
    if (!origin) {
      setError(intl.formatMessage({ id: "endpointDialog.invalid" }));
      return;
    }
    setSaving(true);
    setError(null);
    try {
      await platform.executeDesktopCommand(
        DesktopCommandIds.SetWitCodeEndpointCustom,
        origin,
      );
      onOpenChange(false);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSaving(false);
    }
  };

  const handleOpenChange = (next: boolean) => {
    if (saving) return;
    onOpenChange(next);
  };

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle>{intl.formatMessage({ id: "endpointDialog.title" })}</DialogTitle>
          <DialogDescription>
            {intl.formatMessage({ id: "endpointDialog.description" })}
          </DialogDescription>
        </DialogHeader>
        <form
          noValidate
          onSubmit={(event) => {
            event.preventDefault();
            void handleSave();
          }}
        >
          <label htmlFor="witcode-endpoint-origin" className="text-ui-sm font-medium">
            {intl.formatMessage({ id: "endpointDialog.label" })}
          </label>
          <Input
            id="witcode-endpoint-origin"
            value={value}
            autoFocus
            placeholder="https://example.com"
            onChange={(event) => setValue(event.currentTarget.value)}
          />
          {error ? (
            <p role="alert" className="mt-2 text-ui-sm text-destructive">
              {error}
            </p>
          ) : null}
          <DialogFooter className="mt-4">
            <Button type="button" variant="ghost" disabled={saving} onClick={() => onOpenChange(false)}>
              {intl.formatMessage({ id: "common.cancel" })}
            </Button>
            <Button type="submit" disabled={saving} aria-busy={saving}>
              {intl.formatMessage({ id: "common.saveChanges" })}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
