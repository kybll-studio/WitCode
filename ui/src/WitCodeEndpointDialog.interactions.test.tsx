import { beforeEach, describe, expect, it, vi } from "vitest";

const h = vi.hoisted(() => {
  type Slot = { value: unknown };
  const slots: Slot[] = [];
  let cursor = 0;
  return {
    slots,
    begin: () => {
      cursor = 0;
    },
    useState: (initial: unknown) => {
      const index = cursor++;
      if (!slots[index]) slots[index] = { value: initial };
      const slot = slots[index]!;
      return [slot.value, (next: unknown) => (slot.value = next)];
    },
    useEffect: (_fn: () => unknown) => {},
    executeDesktopCommand: vi.fn(async () => undefined),
    onOpenChange: vi.fn(),
    formatMessage: vi.fn((d: { id: string }) => d.id),
  };
});

vi.mock("react", () => ({
  useState: (initial: unknown) => h.useState(initial),
  useEffect: (fn: () => unknown) => h.useEffect(fn),
}));
vi.mock("react/jsx-runtime", () => ({
  jsx: (type: unknown, props: Record<string, unknown>) => ({ type, props: props ?? {} }),
  jsxs: (type: unknown, props: Record<string, unknown>) => ({ type, props: props ?? {} }),
  Fragment: "Fragment",
}));
vi.mock("react/jsx-dev-runtime", () => ({
  jsxDEV: (type: unknown, props: Record<string, unknown>) => ({ type, props: props ?? {} }),
  Fragment: "Fragment",
}));
vi.mock("@/hooks/usePlatform.js", () => ({
  usePlatform: () => ({ executeDesktopCommand: h.executeDesktopCommand }),
}));
vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({ intl: { formatMessage: h.formatMessage } }),
}));
vi.mock("@/components/ui/dialog.js", () => ({
  Dialog: () => null,
  DialogContent: () => null,
  DialogHeader: () => null,
  DialogTitle: () => null,
  DialogDescription: () => null,
  DialogFooter: () => null,
}));
vi.mock("@/components/ui/button.js", () => ({ Button: () => null }));
vi.mock("@/components/ui/input.js", () => ({
  Input: Object.assign((props: Record<string, unknown>) => props, { __mockInput: true }),
}));

import { WitCodeEndpointDialog } from "@/WitCodeEndpointDialog.js";

type Element = { type: unknown; props: Record<string, unknown> };
function collect(node: unknown, out: Element[] = []): Element[] {
  if (node === null || node === undefined || typeof node !== "object") return out;
  if (Array.isArray(node)) {
    for (const item of node) collect(item, out);
    return out;
  }
  const candidate = node as Element;
  if (candidate.props && typeof candidate.props === "object") {
    out.push(candidate);
    collect(candidate.props.children, out);
  }
  return out;
}

function render(open = true): Element[] {
  h.begin();
  const tree = WitCodeEndpointDialog({ open, onOpenChange: h.onOpenChange, currentOrigin: "" });
  return collect(tree);
}

describe("WitCodeEndpointDialog interactions", () => {
  beforeEach(() => {
    h.slots.length = 0;
    h.executeDesktopCommand.mockClear();
    h.onOpenChange.mockClear();
  });

  it("rejects invalid origin locally without calling the command", async () => {
    const elements = render();
    const input = elements.find(
      (element) => typeof element.type === "function" && "__mockInput" in element.type,
    )!;
    (input.props.onChange as (event: { currentTarget: { value: string } }) => void)({
      currentTarget: { value: "not a url" },
    });
    const form = elements.find((element) => element.props.onSubmit !== undefined)!;
    await (form.props.onSubmit as (event: { preventDefault: () => void }) => Promise<void>)({
      preventDefault: () => {},
    });
    expect(h.executeDesktopCommand).not.toHaveBeenCalled();
  });

  it("calls the custom command with the normalized origin and closes on success", async () => {
    const elements = render();
    const input = elements.find(
      (element) => typeof element.type === "function" && "__mockInput" in element.type,
    )!;
    (input.props.onChange as (event: { currentTarget: { value: string } }) => void)({
      currentTarget: { value: "https://example.com/" },
    });
    // Re-render so handleSave closes over the updated state value.
    const updated = render();
    const form = updated.find((element) => element.props.onSubmit !== undefined)!;
    await (form.props.onSubmit as (event: { preventDefault: () => void }) => Promise<void>)({
      preventDefault: () => {},
    });
    expect(h.executeDesktopCommand).toHaveBeenCalledWith(
      "setWitCodeEndpointCustom",
      "https://example.com",
    );
    expect(h.onOpenChange).toHaveBeenCalledWith(false);
  });
});
