/*
 * WitCode Gen UI sandbox runtime.
 *
 * Single-file, zero-dependency IIFE inlined into the Gen UI sandbox content
 * document by ui/shell/gen-ui/inject.ts. The content document runs in a
 * sandboxed iframe without allow-same-origin (opaque origin), so this script
 * talks to the trusted relay shell through window.parent postMessage using
 * MCP Apps JSON-RPC 2.0 frames. The host side is ui/src/gen-ui/adapters/page.ts
 * (AppBridge, protocol 2026-01-26).
 *
 * Exposes globalThis.__witcodeGenUiRuntime.create(env) so Node unit tests can
 * inject a fake host/DOM without touching real browser globals. In a browser
 * document it boots automatically once.
 *
 * The Tweak object-binding runtime (globalThis.Tweak -> witcode/gen-ui/tweak)
 * is embedded here, adapted from the upstream genUiTweakRuntime.js contract
 * (ui/vendor/witcode/shared/src/gen-ui/tweakProtocol.ts).
 */
(function (global) {
  "use strict";

  // Mirrors ui/vendor/witcode/shared/src/gen-ui/contract.ts.
  var PROTOCOL_VERSION = "2026-01-26";
  var APP_INFO = { name: "witcode-gen-ui", version: "1" };
  var APP_CAPABILITIES = {};
  var METHODS = {
    initialize: "ui/initialize",
    initialized: "ui/notifications/initialized",
    hostContextChanged: "ui/notifications/host-context-changed",
    sizeChanged: "ui/notifications/size-changed",
    openLink: "ui/open-link",
    resourceTeardown: "ui/resource-teardown",
    ping: "ping",
    state: "witcode/gen-ui/state",
    followUp: "witcode/gen-ui/follow-up",
    tweak: "witcode/gen-ui/tweak",
    presentation: "witcode/gen-ui/presentation"
  };
  var CONTEXT_KEYS = {
    state: "witcode/genUiState",
    tweaks: "witcode/genUiTweaks",
    styles: "witcode/genUiStyles"
  };
  var GLOBALS_EVENT = "witcode:set_globals";
  var ERROR_EVENT = "witcode:error";
  var INITIAL_STATE_ID = "witcode-gen-ui-initial-state";
  var GEN_UI_STATE_MAX_BYTES = 16 * 1024;
  var GEN_UI_FOLLOW_UP_PROMPT_MAX = 64 * 1024;
  var GEN_UI_FOLLOW_UP_TITLE_MAX = 250;
  var HANDSHAKE_TIMEOUT_MS = 15000;
  var GEN_UI_STYLE_KEY_RE = /^--gen-ui-[a-z-]+$/;
  var RUNTIME_VERSION = "witcode-gen-ui-runtime/1";
  var TWEAK_MAX_CONTROLS = 12;
  var TWEAK_MAX_PANELS = 64;
  var TWEAK_MAX_OPTIONS = 12;
  var TWEAK_MAX_PAYLOAD_CHARS = 16384;
  var TWEAK_MAX_CHANGES = 64;
  var TWEAK_CONTROL_CALLBACK_MAX = 128;
  var TWEAK_CONTROL_LABEL_MAX = 120;
  var TWEAK_CONTROL_REFERENCE_MAX = 160;
  var TWEAK_TARGET_LABEL_MAX = 80;
  var TWEAK_TARGET_SELECTOR_MAX = 1024;
  var TWEAK_COLOR_RE = /^#(?:[\da-f]{3}|[\da-f]{4}|[\da-f]{6}|[\da-f]{8})$/i;

  function isPlainObject(value) {
    return value !== null && typeof value === "object" && !Array.isArray(value);
  }

  function hasOwn(object, key) {
    return Object.prototype.hasOwnProperty.call(object, key);
  }

  function cloneJson(value) {
    if (value === undefined) return null;
    return JSON.parse(JSON.stringify(value));
  }

  function utf8ByteLength(value) {
    return new TextEncoder().encode(value).byteLength;
  }

  /* ---------------- lightweight validation (host owns full schemas) ---------------- */

  function parseWidgetState(value) {
    if (!isPlainObject(value)) throw new TypeError("Invalid widget state");
    var keys = Object.keys(value);
    for (var i = 0; i < keys.length; i += 1) {
      if (keys[i] !== "modelContent" && keys[i] !== "privateContent") {
        throw new TypeError("Invalid widget state: unrecognized key " + keys[i]);
      }
    }
    var normalized = {
      modelContent: value.modelContent === undefined ? null : value.modelContent,
      privateContent: value.privateContent === undefined ? null : value.privateContent
    };
    var serialized;
    try {
      serialized = JSON.stringify(normalized, function (_key, item) {
        if (
          typeof item === "undefined" ||
          typeof item === "function" ||
          typeof item === "symbol" ||
          typeof item === "bigint" ||
          (typeof item === "number" && !Number.isFinite(item))
        ) {
          throw new TypeError("Widget state must contain JSON values only");
        }
        return item;
      });
    } catch (error) {
      throw error instanceof Error ? error : new Error(String(error));
    }
    if (typeof serialized !== "string") {
      throw new TypeError("Widget state must contain JSON values only");
    }
    if (utf8ByteLength(serialized) > GEN_UI_STATE_MAX_BYTES) {
      throw new RangeError("Widget state exceeds 16 KiB");
    }
    var parsed = JSON.parse(serialized);
    return { modelContent: parsed.modelContent, privateContent: parsed.privateContent };
  }

  function parseFollowUp(value) {
    if (!isPlainObject(value)) throw new TypeError("Invalid follow-up message");
    var keys = Object.keys(value);
    for (var i = 0; i < keys.length; i += 1) {
      if (keys[i] !== "prompt" && keys[i] !== "title") {
        throw new TypeError("Invalid follow-up message: unrecognized key " + keys[i]);
      }
    }
    if (typeof value.prompt !== "string") throw new TypeError("Invalid follow-up prompt");
    var prompt = value.prompt.trim();
    if (prompt.length < 1) throw new TypeError("Follow-up prompt must not be empty");
    if (prompt.length > GEN_UI_FOLLOW_UP_PROMPT_MAX) {
      throw new RangeError("Follow-up prompt exceeds 64 KiB");
    }
    var params = { prompt: prompt };
    if (value.title !== undefined) {
      if (typeof value.title !== "string") throw new TypeError("Invalid follow-up title");
      if (value.title.length > GEN_UI_FOLLOW_UP_TITLE_MAX) {
        throw new RangeError("Follow-up title exceeds 250 characters");
      }
      params.title = value.title;
    }
    return params;
  }

  function parseOpenExternal(value) {
    if (!isPlainObject(value)) throw new TypeError("Expected { href: string }");
    var keys = Object.keys(value);
    if (keys.length !== 1 || keys[0] !== "href" || typeof value.href !== "string") {
      throw new TypeError("Expected { href: string }");
    }
    return value.href;
  }

  function checkExactKeys(object, allowed, label) {
    var keys = Object.keys(object);
    for (var i = 0; i < keys.length; i += 1) {
      if (allowed.indexOf(keys[i]) === -1) {
        throw new TypeError(label + ": unrecognized key " + keys[i]);
      }
    }
  }

  function parseTweakId(value, label) {
    if (typeof value !== "string" || value.length < 1 || value.length > 128) {
      throw new TypeError("Invalid " + label);
    }
    return value;
  }

  function isAnnotationValue(value) {
    return (
      typeof value === "string" ||
      typeof value === "boolean" ||
      (typeof value === "number" && Number.isFinite(value))
    );
  }

  function parseVisualizationAnnotation(value) {
    if (!isPlainObject(value)) throw new TypeError("Invalid visualization annotation");
    checkExactKeys(value, ["active", "selection", "changes"], "visualization annotation");
    if (typeof value.active !== "boolean") {
      throw new TypeError("Invalid visualization annotation active");
    }
    if (!hasOwn(value, "selection") || !hasOwn(value, "changes")) {
      throw new TypeError("Invalid visualization annotation");
    }
    var selection = null;
    if (value.selection !== null) {
      if (!isPlainObject(value.selection)) throw new TypeError("Invalid visualization selection");
      checkExactKeys(value.selection, ["registrationId", "targetId"], "visualization selection");
      if (!hasOwn(value.selection, "registrationId") || !hasOwn(value.selection, "targetId")) {
        throw new TypeError("Invalid visualization selection");
      }
      selection = {
        registrationId: parseTweakId(value.selection.registrationId, "registration id"),
        targetId: parseTweakId(value.selection.targetId, "target id")
      };
    }
    if (!Array.isArray(value.changes) || value.changes.length > 64) {
      throw new TypeError("Invalid visualization changes");
    }
    var changes = [];
    for (var i = 0; i < value.changes.length; i += 1) {
      var change = value.changes[i];
      if (!isPlainObject(change)) throw new TypeError("Invalid visualization change");
      checkExactKeys(
        change,
        ["registrationId", "targetId", "annotationControlChanges"],
        "visualization change"
      );
      if (
        !hasOwn(change, "registrationId") ||
        !hasOwn(change, "targetId") ||
        !hasOwn(change, "annotationControlChanges")
      ) {
        throw new TypeError("Invalid visualization change");
      }
      if (
        !Array.isArray(change.annotationControlChanges) ||
        change.annotationControlChanges.length > 12
      ) {
        throw new TypeError("Invalid annotation control changes");
      }
      var edits = [];
      for (var j = 0; j < change.annotationControlChanges.length; j += 1) {
        var edit = change.annotationControlChanges[j];
        if (!isPlainObject(edit)) throw new TypeError("Invalid annotation control change");
        checkExactKeys(edit, ["callback", "previousValue", "value"], "annotation control change");
        if (!hasOwn(edit, "callback") || !hasOwn(edit, "previousValue") || !hasOwn(edit, "value")) {
          throw new TypeError("Invalid annotation control change");
        }
        if (typeof edit.callback !== "string" || edit.callback.length < 1 || edit.callback.length > 128) {
          throw new TypeError("Invalid annotation callback");
        }
        if (!isAnnotationValue(edit.previousValue) || !isAnnotationValue(edit.value)) {
          throw new TypeError("Invalid annotation control value");
        }
        edits.push({
          callback: edit.callback,
          previousValue: edit.previousValue,
          value: edit.value
        });
      }
      changes.push({
        registrationId: parseTweakId(change.registrationId, "registration id"),
        targetId: parseTweakId(change.targetId, "target id"),
        annotationControlChanges: edits
      });
    }
    return { active: value.active, selection: selection, changes: changes };
  }

  /* ---------------- Tweak runtime (globalThis.Tweak -> witcode/gen-ui/tweak) ---------------- */

  function isTweakValue(control, value) {
    switch (control.type) {
      case "range":
        return (
          typeof value === "number" &&
          Number.isFinite(value) &&
          value >= control.min &&
          value <= control.max
        );
      case "color":
        return typeof value === "string" && TWEAK_COLOR_RE.test(value);
      case "toggle":
        return typeof value === "boolean";
      case "select":
        return (
          typeof value === "string" &&
          Array.isArray(control.options) &&
          control.options.some(function (option) {
            return option.value === value;
          })
        );
      default:
        return false;
    }
  }

  function parseTweakResult(result) {
    if (!isPlainObject(result)) throw new TypeError("Invalid tweak result");
    checkExactKeys(result, ["annotationControls"], "tweak result");
    if (!hasOwn(result, "annotationControls")) return {};
    var controlsContainer = result.annotationControls;
    if (!isPlainObject(controlsContainer)) {
      throw new TypeError("Invalid annotation controls");
    }
    checkExactKeys(controlsContainer, ["controlsMode", "controls"], "annotation controls");
    if (controlsContainer.controlsMode !== "replace") {
      throw new TypeError("Invalid annotation controls mode");
    }
    var list = controlsContainer.controls;
    if (!Array.isArray(list) || list.length < 1 || list.length > TWEAK_MAX_CONTROLS) {
      throw new TypeError("Invalid annotation controls");
    }
    var seenCallbacks = {};
    for (var i = 0; i < list.length; i += 1) {
      var control = list[i];
      if (!isPlainObject(control)) throw new TypeError("Invalid annotation control");
      var type = control.type;
      if (type !== "range" && type !== "color" && type !== "toggle" && type !== "select") {
        throw new TypeError("Invalid annotation control type");
      }
      var allowedKeys = ["type", "callback", "label", "reference", "currentValue"];
      if (type === "range") allowedKeys = allowedKeys.concat(["min", "max", "step"]);
      if (type === "select") allowedKeys = allowedKeys.concat(["options"]);
      checkExactKeys(control, allowedKeys, "annotation control");
      if (
        typeof control.callback !== "string" ||
        control.callback.length < 1 ||
        control.callback.length > TWEAK_CONTROL_CALLBACK_MAX
      ) {
        throw new TypeError("Invalid annotation control callback");
      }
      if (hasOwn(seenCallbacks, control.callback)) {
        throw new TypeError("Duplicate annotation control callback");
      }
      seenCallbacks[control.callback] = true;
      if (
        typeof control.label !== "string" ||
        control.label.length < 1 ||
        control.label.length > TWEAK_CONTROL_LABEL_MAX
      ) {
        throw new TypeError("Invalid annotation control label");
      }
      if (
        control.reference !== undefined &&
        (typeof control.reference !== "string" ||
          control.reference.length > TWEAK_CONTROL_REFERENCE_MAX)
      ) {
        throw new TypeError("Invalid annotation control reference");
      }
      if (
        type === "range" &&
        (typeof control.min !== "number" ||
          !Number.isFinite(control.min) ||
          typeof control.max !== "number" ||
          !Number.isFinite(control.max) ||
          typeof control.step !== "number" ||
          !Number.isFinite(control.step) ||
          control.step <= 0)
      ) {
        throw new TypeError("Invalid range control");
      }
      if (type === "select") {
        if (
          !Array.isArray(control.options) ||
          control.options.length < 1 ||
          control.options.length > TWEAK_MAX_OPTIONS
        ) {
          throw new TypeError("Invalid select options");
        }
        for (var j = 0; j < control.options.length; j += 1) {
          var option = control.options[j];
          if (!isPlainObject(option)) throw new TypeError("Invalid select option");
          checkExactKeys(option, ["label", "value"], "select option");
          if (
            typeof option.label !== "string" ||
            option.label.length < 1 ||
            option.label.length > TWEAK_CONTROL_LABEL_MAX ||
            typeof option.value !== "string" ||
            option.value.length > TWEAK_CONTROL_LABEL_MAX
          ) {
            throw new TypeError("Invalid select option");
          }
        }
      }
      if (!isTweakValue(control, control.currentValue)) {
        throw new TypeError("Invalid annotation control current value");
      }
    }
    if (JSON.stringify(controlsContainer).length > TWEAK_MAX_PAYLOAD_CHARS) {
      throw new TypeError("Annotation controls exceed the maximum size");
    }
    return { annotationControls: controlsContainer };
  }

  function isValidTweakAnnotationShape(next) {
    if (next == null) return true;
    if (typeof next !== "object" || Array.isArray(next)) return false;
    if (typeof next.active !== "boolean") return false;
    if (!Array.isArray(next.changes) || next.changes.length > TWEAK_MAX_CHANGES) return false;
    for (var i = 0; i < next.changes.length; i += 1) {
      var change = next.changes[i];
      if (
        change == null ||
        typeof change !== "object" ||
        typeof change.registrationId !== "string" ||
        typeof change.targetId !== "string" ||
        !Array.isArray(change.annotationControlChanges) ||
        change.annotationControlChanges.length > TWEAK_MAX_CONTROLS
      ) {
        return false;
      }
      for (var j = 0; j < change.annotationControlChanges.length; j += 1) {
        var edit = change.annotationControlChanges[j];
        if (edit == null || typeof edit !== "object" || typeof edit.callback !== "string") {
          return false;
        }
      }
    }
    return true;
  }

  function sanitizeTweakLabel(value) {
    var out = "";
    var pendingSpace = false;
    for (var i = 0; i < value.length; i += 1) {
      var code = value.charCodeAt(i);
      var dropped =
        code <= 0x1f ||
        (code >= 0x7f && code <= 0x9f) ||
        code === 0x61c ||
        code === 0x200e ||
        code === 0x200f ||
        (code >= 0x2028 && code <= 0x202e) ||
        (code >= 0x2066 && code <= 0x2069);
      var whitespace =
        code === 0x20 ||
        code === 0xa0 ||
        code === 0x1680 ||
        (code >= 0x2000 && code <= 0x200a) ||
        code === 0x2028 ||
        code === 0x2029 ||
        code === 0x202f ||
        code === 0x205f ||
        code === 0x3000 ||
        code === 0xfeff;
      if (dropped || whitespace) {
        if (out.length > 0) pendingSpace = true;
        continue;
      }
      if (pendingSpace) {
        out += " ";
        pendingSpace = false;
      }
      out += value.charAt(i);
    }
    return out;
  }

  function installTweakRuntime(options) {
    var doc = options.doc;
    var hostGlobal = options.hostGlobal;
    var ElementCtor = options.Element;
    var WeakRefCtor = options.WeakRef;
    var MutationObserverCtor = options.MutationObserver;
    var callTweak = options.callTweak;
    var reportError = options.reportError;

    var panels = new Map();
    var targetIds = new WeakMap();
    var tweakStates = new WeakMap();
    var nextPanelId = 0;
    var nextTargetId = 0;
    var stopped = false;
    var command = null;
    var previews = new Map();
    var observer = null;

    var makeWeakRef =
      typeof WeakRefCtor === "function"
        ? function (value) {
            return new WeakRefCtor(value);
          }
        : function (value) {
            return {
              deref: function () {
                return value;
              }
            };
          };

    var cssApi = hostGlobal ? hostGlobal.CSS : null;

    function addHostListener(type, listener, capture) {
      if (hostGlobal && typeof hostGlobal.addEventListener === "function") {
        hostGlobal.addEventListener(type, listener, capture === true);
      }
    }

    function removeHostListener(type, listener, capture) {
      if (hostGlobal && typeof hostGlobal.removeEventListener === "function") {
        hostGlobal.removeEventListener(type, listener, capture === true);
      }
    }

    function isElementInstance(value) {
      if (ElementCtor) return value instanceof ElementCtor;
      return (
        value !== null &&
        typeof value === "object" &&
        typeof value.getAttribute === "function" &&
        value.ownerDocument === doc
      );
    }

    function sendTweak(message) {
      if (callTweak == null) return Promise.resolve(null);
      return Promise.resolve()
        .then(function () {
          return callTweak(message);
        })
        .catch(function () {
          return null;
        });
    }

    function liveTarget(panel) {
      var target = panel.target.deref();
      return target != null && target.isConnected && target.ownerDocument === doc
        ? target
        : null;
    }

    function owners() {
      var result = new Map();
      panels.forEach(function (panel) {
        var target = liveTarget(panel);
        if (target != null && panel.accepted != null) {
          result.set(target, panel);
        }
      });
      return result;
    }

    function setValue(binding, value) {
      if (liveTarget(binding.panel) == null) return;
      try {
        if (binding.object[binding.property] === value) return;
        binding.object[binding.property] = value;
        if (typeof binding.panel.onChange === "function") binding.panel.onChange();
      } catch (error) {
        if (reportError) reportError(error);
      }
    }

    function syncPreviews() {
      var desired = new Map();
      var activeOwners = owners();
      var changes = command && Array.isArray(command.changes) ? command.changes : [];
      for (var ci = 0; ci < changes.length; ci += 1) {
        var change = changes[ci];
        var panel = panels.get(change.registrationId);
        if (panel == null || panel.targetId !== change.targetId) continue;
        var live = liveTarget(panel);
        if (live == null || activeOwners.get(live) !== panel) continue;
        // Globals may precede an update's acknowledgement. Keep accepted
        // previews while adding bindings without recapturing edited values.
        if (panel.inFlight) {
          previews.forEach(function (value, binding) {
            if (binding.panel === panel) desired.set(binding, value);
          });
          continue;
        }
        var edits = Array.isArray(change.annotationControlChanges)
          ? change.annotationControlChanges
          : [];
        for (var ei = 0; ei < edits.length; ei += 1) {
          var edit = edits[ei];
          var binding = panel.bindings.get(edit.callback);
          var control = null;
          if (panel.accepted != null) {
            for (var k = 0; k < panel.accepted.length; k += 1) {
              if (panel.accepted[k].callback === edit.callback) {
                control = panel.accepted[k];
                break;
              }
            }
          }
          if (
            binding != null &&
            control != null &&
            edit.previousValue === control.currentValue &&
            edit.value !== control.currentValue &&
            isTweakValue(control, edit.value)
          ) {
            desired.set(binding, edit.value);
          }
        }
      }
      var previous = previews;
      previews = desired;
      previous.forEach(function (_value, binding) {
        if (previews !== desired) return;
        if (!desired.has(binding)) setValue(binding, binding.control.currentValue);
      });
      desired.forEach(function (value, binding) {
        if (previews !== desired) return;
        if (previous.get(binding) !== value) setValue(binding, value);
      });
    }

    function targetSnapshot(panel) {
      var target = liveTarget(panel);
      if (target == null) throw new TypeError("Tweak container is unavailable");
      var parts = [];
      var element = target;
      while (element != null && parts.length < 12) {
        var id =
          element.id && cssApi && typeof cssApi.escape === "function"
            ? cssApi.escape(element.id)
            : null;
        if (id && id.length < 256) {
          parts.unshift("#" + id);
          break;
        }
        var index = 1;
        var sibling = element.previousElementSibling;
        while (sibling != null) {
          if (sibling.localName === element.localName) index += 1;
          sibling = sibling.previousElementSibling;
        }
        parts.unshift(element.localName + ":nth-of-type(" + index + ")");
        element = element.parentElement;
      }
      var labelCandidates = [
        target.getAttribute("aria-label"),
        target.getAttribute("title"),
        target.id,
        target.localName
      ];
      var label = "";
      for (var i = 0; i < labelCandidates.length; i += 1) {
        var candidate = labelCandidates[i];
        if (candidate == null) continue;
        candidate = sanitizeTweakLabel(candidate);
        if (candidate) {
          label = candidate;
          break;
        }
      }
      var rect = target.getBoundingClientRect();
      return {
        id: panel.targetId,
        label: label.slice(0, TWEAK_TARGET_LABEL_MAX),
        selector: parts.join(" > ").slice(0, TWEAK_TARGET_SELECTOR_MAX),
        tagName: target.localName.toLowerCase(),
        rect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height }
      };
    }

    function disposePanel(panel) {
      if (panel.disposed) return;
      panel.disposed = true;
      if (panels.delete(panel.id)) {
        syncPreviews();
        panel.pending.then(function () {
          return sendTweak({ type: "dispose", registrationId: panel.id });
        });
      }
      panel.bindings.clear();
      panel.controls = [];
      panel.accepted = null;
    }

    function queue(panel, control, target) {
      panel.pending = panel.pending.then(function () {
        if (panel.disposed || stopped) return undefined;
        if (liveTarget(panel) == null) {
          disposePanel(panel);
          return undefined;
        }
        // Rejected bindings must not leak into additions that are already queued.
        var type = panel.accepted == null ? "register" : "update";
        panel.inFlight = true;
        return sendTweak({
          type: type,
          registrationId: panel.id,
          annotationControls: {
            controlsMode: "replace",
            controls: (panel.accepted == null ? [] : panel.accepted).concat([control])
          },
          targets: [target]
        }).then(function (result) {
          panel.inFlight = false;
          if (panel.disposed) return undefined;
          if (
            result != null &&
            isPlainObject(result.annotationControls) &&
            Array.isArray(result.annotationControls.controls)
          ) {
            panel.accepted = result.annotationControls.controls;
          } else {
            panel.controls = panel.controls.filter(function (candidate) {
              return candidate.callback !== control.callback;
            });
            panel.bindings.delete(control.callback);
            if (type === "register") {
              disposePanel(panel);
              return undefined;
            }
          }
          syncPreviews();
          return undefined;
        });
      });
    }

    function ensureObserver() {
      if (observer !== null || typeof MutationObserverCtor !== "function") return;
      observer = new MutationObserverCtor(function () {
        var snapshot = [];
        panels.forEach(function (panel) {
          snapshot.push(panel);
        });
        for (var i = 0; i < snapshot.length; i += 1) {
          var panel = snapshot[i];
          if (liveTarget(panel) == null) {
            if (
              command &&
              command.active &&
              command.selection &&
              command.selection.registrationId === panel.id
            ) {
              closeSelection();
            }
            disposePanel(panel);
          }
        }
      });
      if (typeof observer.observe === "function") {
        observer.observe(doc, { childList: true, subtree: true });
      }
    }

    function bindControl(instance, object, property, definition) {
      var state = tweakStates.get(instance);
      var panel = state ? state.panel : null;
      if ((state && state.disposed) || (panel && panel.disposed)) {
        throw new Error("Tweak has been disposed");
      }
      if (!(callTweak != null && !stopped)) return instance;
      if (!isTweakValue(definition, definition.currentValue)) {
        throw new TypeError("Tweak bindings require a valid current value");
      }
      if (
        panel.controls.length >= TWEAK_MAX_CONTROLS ||
        (!panels.has(panel.id) && panels.size >= TWEAK_MAX_PANELS)
      ) {
        throw new RangeError("Too many Tweak controls");
      }
      panel.nextControlId += 1;
      var callback = panel.id + "-" + panel.nextControlId;
      var nextDefinition = {};
      for (var key in definition) {
        if (hasOwn(definition, key)) nextDefinition[key] = definition[key];
      }
      nextDefinition.callback = callback;
      var payload = JSON.stringify({
        controlsMode: "replace",
        controls: panel.controls.concat([nextDefinition])
      });
      if (payload.length > TWEAK_MAX_PAYLOAD_CHARS) {
        throw new RangeError("Tweak controls exceed the maximum size");
      }
      var annotationControls = JSON.parse(payload);
      var control = annotationControls.controls[annotationControls.controls.length - 1];
      var target = targetSnapshot(panel);
      panel.controls = annotationControls.controls;
      panel.bindings.set(callback, {
        panel: panel,
        object: object,
        property: property,
        control: control
      });
      panels.set(panel.id, panel);
      ensureObserver();
      queue(panel, control, target);
      return instance;
    }

    function closeSelection() {
      command = {
        active: false,
        selection: command ? command.selection : null,
        changes: command ? command.changes : []
      };
      return sendTweak({ type: "escape" });
    }

    function applyAnnotation(next) {
      if (!isValidTweakAnnotationShape(next)) return;
      command = next;
      syncPreviews();
    }

    function onGlobals(event) {
      // Host-driven annotation updates go through tweakRuntime.applyAnnotation
      // directly. A page script cannot produce a trusted custom event, so
      // synthetic witcode:set_globals events must not drive Tweak state.
      if (!event || !event.isTrusted) return;
      var detail = event.detail;
      var globals = detail ? detail.globals : null;
      if (globals == null || !hasOwn(globals, "visualizationAnnotation")) return;
      applyAnnotation(globals.visualizationAnnotation);
    }

    function onPointerEvent(event) {
      if (
        !command ||
        !command.active ||
        !event ||
        !event.isTrusted ||
        event.button !== 0 ||
        event.defaultPrevented
      ) {
        return;
      }
      var activeOwners = owners();
      var path = typeof event.composedPath === "function" ? event.composedPath() : [];
      for (var i = 0; i < path.length; i += 1) {
        var panel = activeOwners.get(path[i]);
        if (panel != null) {
          if (event.type === "click") {
            sendTweak({
              type: "select",
              registrationId: panel.id,
              targetId: panel.targetId
            });
          }
          if (typeof event.preventDefault === "function") event.preventDefault();
          if (typeof event.stopImmediatePropagation === "function") {
            event.stopImmediatePropagation();
          }
          return;
        }
      }
      if (event.type === "click") void closeSelection();
    }

    function onKeyDown(event) {
      if (
        !command ||
        !command.active ||
        !event ||
        !event.isTrusted ||
        event.key !== "Escape" ||
        event.defaultPrevented ||
        event.isComposing
      ) {
        return;
      }
      if (typeof event.preventDefault === "function") event.preventDefault();
      void closeSelection();
    }

    function stop() {
      if (stopped) return;
      stopped = true;
      command = null;
      syncPreviews();
      var activePanels = [];
      panels.forEach(function (panel) {
        activePanels.push(panel);
      });
      for (var i = 0; i < activePanels.length; i += 1) disposePanel(activePanels[i]);
      if (observer !== null) {
        if (typeof observer.disconnect === "function") observer.disconnect();
        observer = null;
      }
      removeHostListener("witcode:set_globals", onGlobals, false);
      removeHostListener("pointerdown", onPointerEvent, true);
      removeHostListener("mousedown", onPointerEvent, true);
      removeHostListener("click", onPointerEvent, true);
      removeHostListener("keydown", onKeyDown, false);
      removeHostListener("pagehide", onPageHide, false);
    }

    function onPageHide(event) {
      if (!event || !event.isTrusted) return;
      stop();
    }

    class Tweak {
      constructor(options) {
        if (options === null || typeof options !== "object") {
          throw new TypeError("Tweak options must be an object");
        }
        var container = options.container;
        var onChange = options.onChange;
        tweakStates.set(this, { panel: null, disposed: false });
        if (!(callTweak != null && !stopped)) return;
        if (!isElementInstance(container) || container.ownerDocument !== doc) {
          throw new TypeError("Tweak needs a component element as its container");
        }
        var targetId = targetIds.get(container);
        if (targetId == null) {
          nextTargetId += 1;
          targetId = String(nextTargetId);
          targetIds.set(container, targetId);
        }
        nextPanelId += 1;
        var panel = {
          id: "tweak-" + nextPanelId,
          targetId: targetId,
          target: makeWeakRef(container),
          onChange: onChange,
          bindings: new Map(),
          nextControlId: 0,
          controls: [],
          accepted: null,
          pending: Promise.resolve(),
          inFlight: false,
          disposed: false
        };
        tweakStates.get(this).panel = panel;
      }

      get supported() {
        return callTweak != null && !stopped;
      }

      addSlider(object, property, options) {
        if (options === undefined) options = {};
        var min = options.min;
        var max = options.max;
        var step = options.step === undefined ? 1 : options.step;
        var unit = options.unit;
        var label = options.label == null ? property : options.label;
        var reference = options.reference;
        return bindControl(this, object, property, {
          type: "range",
          label: unit ? label + " (" + unit + ")" : label,
          reference: reference,
          currentValue: object[property],
          min: min,
          max: max,
          step: step
        });
      }

      addColorPicker(object, property, options) {
        if (options === undefined) options = {};
        var label = options.label === undefined ? property : options.label;
        var reference = options.reference;
        return bindControl(this, object, property, {
          type: "color",
          label: label,
          reference: reference,
          currentValue: object[property]
        });
      }

      addToggle(object, property, options) {
        if (options === undefined) options = {};
        var label = options.label === undefined ? property : options.label;
        var reference = options.reference;
        return bindControl(this, object, property, {
          type: "toggle",
          label: label,
          reference: reference,
          currentValue: object[property]
        });
      }

      addSelect(object, property, options) {
        var optionList = options.options.map(function (option) {
          return typeof option === "string"
            ? { label: option, value: option }
            : { label: option.label, value: option.value };
        });
        var label = options.label === undefined ? property : options.label;
        var reference = options.reference;
        return bindControl(this, object, property, {
          type: "select",
          label: label,
          reference: reference,
          currentValue: object[property],
          options: optionList
        });
      }

      dispose() {
        var state = tweakStates.get(this);
        if (!state) return;
        state.disposed = true;
        if (state.panel != null) disposePanel(state.panel);
      }
    }

    if (hostGlobal) hostGlobal.Tweak = Tweak;
    if (callTweak != null) {
      addHostListener("witcode:set_globals", onGlobals, false);
      addHostListener("pointerdown", onPointerEvent, true);
      addHostListener("mousedown", onPointerEvent, true);
      addHostListener("click", onPointerEvent, true);
      addHostListener("keydown", onKeyDown, false);
      addHostListener("pagehide", onPageHide, false);
    }

    return { stop: stop, applyAnnotation: applyAnnotation };
  }

  /* ---------------- runtime factory ---------------- */

  function createGenUiRuntime(env) {
    var parent = env.parent;
    var win = env.win;
    var doc = env.doc;
    var CustomEventCtor =
      env.CustomEvent ||
      (typeof global.CustomEvent === "function" ? global.CustomEvent : null);
    var AnchorCtor = env.HTMLAnchorElement;

    var nextId = 1;
    var pending = new Map();
    var closed = false;
    var saves = Promise.resolve();
    var sizeObserver = null;

    var readyResolve;
    var readyReject;
    var ready = new Promise(function (resolve, reject) {
      readyResolve = resolve;
      readyReject = reject;
    });
    // Handshake failures are surfaced through witcode:error; keep the internal
    // promise marked as handled so Node does not treat it as unhandled.
    ready.catch(function () {});

    /* ---------- events ---------- */

    function makeEvent(type, detail) {
      if (CustomEventCtor) {
        try {
          return new CustomEventCtor(type, { detail: detail });
        } catch (_error) {
          // Fall through to a plain event object for minimal hosts.
        }
      }
      return { type: type, detail: detail };
    }

    function dispatchWindowEvent(type, detail) {
      try {
        win.dispatchEvent(makeEvent(type, detail));
      } catch (_error) {
        // A broken event target must not take down the protocol loop.
      }
    }

    function dispatchError(error) {
      dispatchWindowEvent(ERROR_EVENT, String(error));
    }

    function addListener(target, type, listener) {
      if (target && typeof target.addEventListener === "function") {
        target.addEventListener(type, listener);
      }
    }

    function removeListener(target, type, listener) {
      if (target && typeof target.removeEventListener === "function") {
        target.removeEventListener(type, listener);
      }
    }

    /* ---------- initial state ---------- */

    function readInitialStateRaw() {
      if (env.initialRaw !== undefined) return env.initialRaw;
      try {
        var element =
          doc && typeof doc.getElementById === "function"
            ? doc.getElementById(INITIAL_STATE_ID)
            : null;
        if (element && typeof element.textContent === "string") return element.textContent;
      } catch (_error) {
        // Fall back to null state when the document is incomplete.
      }
      return "null";
    }

    var state = null;
    var initialStateError = null;
    (function readInitialState() {
      var raw = readInitialStateRaw();
      try {
        var parsed = JSON.parse(raw === null || raw === undefined ? "null" : String(raw));
        state = parsed === null ? null : parseWidgetState(parsed);
      } catch (error) {
        state = null;
        initialStateError = error;
      }
    })();

    /* ---------- JSON-RPC 2.0 transport over window.parent ---------- */

    function send(frame) {
      parent.postMessage(frame, "*");
    }

    function requestWithId(method, params, onId) {
      return new Promise(function (resolve, reject) {
        if (closed) {
          reject(new Error("Gen UI runtime is closed"));
          return;
        }
        var id = nextId;
        nextId += 1;
        if (typeof onId === "function") onId(id);
        pending.set(id, { resolve: resolve, reject: reject });
        var frame = { jsonrpc: "2.0", id: id, method: method };
        if (params !== undefined) frame.params = params;
        try {
          send(frame);
        } catch (error) {
          pending.delete(id);
          reject(error);
        }
      });
    }

    function request(method, params) {
      return requestWithId(method, params, null);
    }

    function notify(method, params) {
      if (closed) return;
      var frame = { jsonrpc: "2.0", method: method };
      if (params !== undefined) frame.params = params;
      send(frame);
    }

    function sendResult(id, result) {
      send({ jsonrpc: "2.0", id: id, result: result });
    }

    function sendError(id, code, message) {
      send({ jsonrpc: "2.0", id: id, error: { code: code, message: message } });
    }

    /* ---------- Tweak runtime (installed before page scripts run) ---------- */

    var tweakGlobal = env.tweakGlobal || win;

    function callTweak(message) {
      return ready
        .then(function () {
          return request(METHODS.tweak, message);
        })
        .then(function (result) {
          return parseTweakResult(result);
        });
    }

    var tweakRuntime = installTweakRuntime({
      doc: doc,
      hostGlobal: tweakGlobal,
      Element: env.Element || (typeof global.Element === "function" ? global.Element : null),
      WeakRef: env.WeakRef || (typeof global.WeakRef === "function" ? global.WeakRef : null),
      MutationObserver:
        env.MutationObserver ||
        (typeof global.MutationObserver === "function" ? global.MutationObserver : null),
      callTweak: callTweak,
      reportError: function (error) {
        if (tweakGlobal && typeof tweakGlobal.reportError === "function") {
          try {
            tweakGlobal.reportError(error);
            return;
          } catch (_reportError) {
            // Fall through to the witcode:error event.
          }
        }
        dispatchError(error);
      }
    });

    function onMessage(event) {
      if (closed) return;
      // Host messages come from the parent frame as real browser postMessage
      // events. A sandbox page cannot forge a trusted MessageEvent, so reject
      // synthetic events that could drive applyAnnotation/teardown/RPC replies.
      if (!event || !event.isTrusted || event.source !== parent) return;
      var message = event.data;
      if (!isPlainObject(message) || message.jsonrpc !== "2.0") return;
      if (typeof message.method === "string") {
        if (message.id !== undefined && message.id !== null) {
          handleHostRequest(message);
        } else {
          handleHostNotification(message);
        }
        return;
      }
      if (message.id === undefined || message.id === null) return;
      var entry = pending.get(message.id);
      if (!entry) return;
      pending.delete(message.id);
      if (message.error !== undefined && message.error !== null) {
        var error = new Error(
          isPlainObject(message.error) && typeof message.error.message === "string"
            ? message.error.message
            : "JSON-RPC error"
        );
        if (isPlainObject(message.error)) {
          if (typeof message.error.code === "number") error.code = message.error.code;
          if (message.error.data !== undefined) error.data = message.error.data;
        }
        entry.reject(error);
        return;
      }
      entry.resolve(message.result);
    }

    function handleHostRequest(message) {
      if (message.method === METHODS.resourceTeardown) {
        sendResult(message.id, {});
        dispose();
        return;
      }
      if (message.method === METHODS.ping) {
        sendResult(message.id, {});
        return;
      }
      sendError(message.id, -32601, "Method not found: " + String(message.method));
    }

    function handleHostNotification(message) {
      if (message.method === METHODS.hostContextChanged) {
        applyContext(message.params);
      }
      // Unknown notifications are ignored on purpose.
    }

    /* ---------- host context projection ---------- */

    function applyContext(context) {
      if (!isPlainObject(context)) return;
      if (hasOwn(context, CONTEXT_KEYS.state)) {
        var nextState = context[CONTEXT_KEYS.state];
        if (nextState === null) {
          state = null;
        } else {
          try {
            state = parseWidgetState(nextState);
          } catch (error) {
            dispatchError(error);
          }
        }
      }
      var root = doc ? doc.documentElement : null;
      if (context.theme === "dark" || context.theme === "light") {
        if (root) {
          if (root.dataset) root.dataset.theme = context.theme;
          if (root.style) root.style.colorScheme = context.theme;
        }
      }
      if (root && root.style && typeof root.style.setProperty === "function") {
        var variables =
          isPlainObject(context.styles) && isPlainObject(context.styles.variables)
            ? context.styles.variables
            : null;
        if (variables) {
          var variableNames = Object.keys(variables);
          for (var i = 0; i < variableNames.length; i += 1) {
            var variableName = variableNames[i];
            var variableValue = variables[variableName];
            if (variableName.indexOf("--") === 0 && typeof variableValue === "string") {
              root.style.setProperty(variableName, variableValue);
            }
          }
        }
        var controls = context[CONTEXT_KEYS.styles];
        if (controls !== undefined && controls !== null) {
          if (isPlainObject(controls)) {
            var controlNames = Object.keys(controls);
            for (var j = 0; j < controlNames.length; j += 1) {
              var controlName = controlNames[j];
              var controlValue = controls[controlName];
              if (GEN_UI_STYLE_KEY_RE.test(controlName) && typeof controlValue === "string") {
                root.style.setProperty(controlName, controlValue);
              }
            }
          } else {
            dispatchError(new TypeError("Invalid witcode/genUiStyles context"));
          }
        }
      }
      var annotation = null;
      if (context[CONTEXT_KEYS.tweaks] !== undefined) {
        try {
          annotation = parseVisualizationAnnotation(context[CONTEXT_KEYS.tweaks]);
        } catch (error) {
          dispatchError(error);
          annotation = null;
        }
      }
      // The public witcode:set_globals event is read-only for page scripts; pass
      // the parsed annotation to the Tweak runtime internally because the
      // runtime-dispatched CustomEvent is untrusted by DOM rules.
      tweakRuntime.applyAnnotation(annotation);
      var themeValue = root && root.dataset ? root.dataset.theme : undefined;
      dispatchWindowEvent(GLOBALS_EVENT, {
        globals: {
          widgetState: cloneJson(state),
          theme: themeValue,
          visualizationAnnotation: annotation
        }
      });
    }

    /* ---------- window.witcode ---------- */

    var api = Object.freeze({
      get widgetState() {
        return cloneJson(state);
      },
      setWidgetState: function (value) {
        var next;
        try {
          next = parseWidgetState(value);
        } catch (error) {
          return Promise.reject(error);
        }
        var saved = saves
          .catch(function () {
            return undefined;
          })
          .then(function () {
            return ready;
          })
          .then(function () {
            return request(METHODS.state, { state: next });
          })
          .then(function () {
            return undefined;
          });
        saves = saved;
        return saved;
      },
      sendFollowUpMessage: function (value) {
        var params;
        try {
          params = parseFollowUp(value);
        } catch (error) {
          return Promise.reject(error);
        }
        return saves
          .catch(function () {
            // A failed save is reported to its own setWidgetState caller; it
            // must not permanently block later follow-up messages.
            return undefined;
          })
          .then(function () {
            return ready;
          })
          .then(function () {
            return request(METHODS.followUp, params);
          })
          .then(function () {
            return undefined;
          });
      },
      openExternal: function (value) {
        var href;
        try {
          href = parseOpenExternal(value);
        } catch (error) {
          return Promise.reject(error);
        }
        return ready
          .then(function () {
            return request(METHODS.openLink, { url: href });
          })
          .then(function (result) {
            if (result && result.isError === true) {
              throw new Error("External link was denied");
            }
            return undefined;
          })
          .catch(function () {
            throw new Error("External link was denied");
          });
      }
    });
    Object.defineProperty(win, "witcode", {
      value: api,
      writable: false,
      configurable: false
    });

    /* ---------- anchor interception ---------- */

    function isAnchorNode(node) {
      if (AnchorCtor) return node instanceof AnchorCtor;
      return (
        node !== null &&
        typeof node === "object" &&
        String(node.tagName || "").toUpperCase() === "A"
      );
    }

    function onAnchor(event) {
      if (!event || event.defaultPrevented) return;
      if (event.button !== 0 && event.button !== 1) return;
      var path = typeof event.composedPath === "function" ? event.composedPath() : [];
      var anchor = null;
      for (var i = 0; i < path.length; i += 1) {
        if (isAnchorNode(path[i])) {
          anchor = path[i];
          break;
        }
      }
      if (!anchor) return;
      var rawHref =
        typeof anchor.getAttribute === "function" ? anchor.getAttribute("href") : null;
      var href = (rawHref || "").trim();
      if (!href || href.charAt(0) === "#") return;
      // Only trusted user clicks are intercepted: synthetic anchor clicks from
      // page scripts must not suppress the page's own default behavior. Native
      // navigation is blocked by the sandbox; links open through the host.
      if (!event.isTrusted) return;
      if (typeof event.preventDefault === "function") event.preventDefault();
      var hasDownload =
        typeof anchor.hasAttribute === "function" && anchor.hasAttribute("download");
      if (hasDownload) return;
      api.openExternal({ href: href }).catch(function (error) {
        dispatchError(error);
      });
    }

    /* ---------- presentation events ---------- */

    function present(params) {
      ready
        .then(function () {
          return request(METHODS.presentation, params);
        })
        .then(
          function () {
            return undefined;
          },
          function () {
            return undefined;
          }
        );
    }

    function onPointerEnter(event) {
      if (!event || !event.isTrusted) return;
      present({ hovered: true });
    }

    function onPointerLeave(event) {
      if (!event || !event.isTrusted) return;
      present({ hovered: false });
    }

    function onKeyDown(event) {
      if (!event || !event.isTrusted) return;
      if (event.key === "Escape" && !event.defaultPrevented) {
        present({ escape: true });
      }
    }

    /* ---------- content size observer ---------- */

    function startContentSizeObserver() {
      if (closed || sizeObserver) return;
      var body = doc ? doc.body : null;
      if (!body) return;
      var ResizeObserverCtor = env.ResizeObserver;
      var MutationObserverCtor = env.MutationObserver;
      var getComputedStyleFn = env.getComputedStyle;
      if (!ResizeObserverCtor || !MutationObserverCtor || !getComputedStyleFn) return;

      var raf =
        typeof env.requestAnimationFrame === "function"
          ? env.requestAnimationFrame
          : function (callback) {
              return typeof env.setTimeout === "function" ? env.setTimeout(callback, 0) : 0;
            };
      var caf =
        typeof env.cancelAnimationFrame === "function"
          ? env.cancelAnimationFrame
          : function (id) {
              if (typeof env.clearTimeout === "function") env.clearTimeout(id);
            };
      var range = typeof doc.createRange === "function" ? doc.createRange() : null;
      var previous;
      var frame;
      var roots = [];
      var stopped = false;
      var cleanup;

      function schedule() {
        if (stopped || closed) return;
        if (frame !== undefined) return;
        frame = raf(report);
      }

      function report() {
        frame = undefined;
        if (stopped || closed) return;
        var style = getComputedStyleFn(body) || {};
        var top = parseFloat(style.paddingTop) || 0;
        var bottom = parseFloat(style.paddingBottom) || 0;
        var bodyRect = body.getBoundingClientRect();
        var contentTop = bodyRect.top + top;
        var extent = 0;
        if (roots.length === 0) {
          if (range && typeof range.selectNodeContents === "function") {
            range.selectNodeContents(body);
            extent = range.getBoundingClientRect().height;
          } else {
            extent = Math.max(body.scrollHeight || 0, bodyRect.height || 0);
          }
        } else if (roots.length === 1) {
          var child = roots[0];
          var rect = child.getBoundingClientRect();
          extent =
            Math.max(child.scrollHeight || 0, rect.height) + Math.max(0, rect.top - contentTop);
        } else {
          for (var i = 0; i < roots.length; i += 1) {
            extent = Math.max(extent, roots[i].getBoundingClientRect().bottom - contentTop);
          }
        }
        var width =
          typeof env.getInnerWidth === "function"
            ? env.getInnerWidth()
            : typeof win.innerWidth === "number"
              ? win.innerWidth
              : 0;
        var viewport =
          typeof env.getInnerHeight === "function"
            ? env.getInnerHeight()
            : typeof win.innerHeight === "number"
              ? win.innerHeight
              : 0;
        var next = { height: extent + top + bottom, width: width, viewport: viewport };
        var last = previous;
        previous = next;
        // vh/% layouts grow with the host viewport; do not feed that back as new content height.
        if (
          last &&
          next.width === last.width &&
          next.height - last.height === next.viewport - last.viewport
        ) {
          return;
        }
        notify(METHODS.sizeChanged, {
          width: next.width,
          height: Math.ceil(next.height)
        });
      }

      var sizes = new ResizeObserverCtor(schedule);

      function refreshRoots() {
        if (stopped || closed) return;
        var children = body.children ? Array.prototype.slice.call(body.children) : [];
        var next = [];
        for (var i = 0; i < children.length; i += 1) {
          var candidate = children[i];
          var tag = String(candidate.tagName || "").toUpperCase();
          if (tag === "SCRIPT" || tag === "STYLE") continue;
          if (
            typeof candidate.getAttribute === "function" &&
            candidate.getAttribute("role") === "tooltip"
          ) {
            continue;
          }
          next.push(candidate);
        }
        for (var j = 0; j < roots.length; j += 1) {
          if (next.indexOf(roots[j]) === -1 && typeof sizes.unobserve === "function") {
            sizes.unobserve(roots[j]);
          }
        }
        for (var k = 0; k < next.length; k += 1) {
          if (roots.indexOf(next[k]) === -1) sizes.observe(next[k]);
        }
        roots = next;
        schedule();
      }

      cleanup = function () {
        if (stopped) return;
        stopped = true;
        if (typeof sizes.disconnect === "function") sizes.disconnect();
        if (typeof mutations.disconnect === "function") mutations.disconnect();
        removeListener(win, "resize", schedule);
        removeListener(win, "pagehide", onPageHide);
        if (frame !== undefined && typeof caf === "function") caf(frame);
        frame = undefined;
        sizeObserver = null;
      };

      function onPageHide() {
        cleanup();
      }

      sizes.observe(body);
      refreshRoots();
      var mutations = new MutationObserverCtor(refreshRoots);
      mutations.observe(body, { childList: true });
      addListener(win, "resize", schedule);
      addListener(win, "pagehide", onPageHide);
      sizeObserver = { stop: cleanup };
    }

    function stopContentSizeObserver() {
      if (sizeObserver) sizeObserver.stop();
    }

    /* ---------- lifecycle ---------- */

    function dispose() {
      if (closed) return;
      closed = true;
      tweakRuntime.stop();
      stopContentSizeObserver();
      removeListener(win, "message", onMessage);
      removeListener(win, "click", onAnchor);
      removeListener(win, "auxclick", onAnchor);
      if (doc && doc.documentElement) {
        removeListener(doc.documentElement, "pointerenter", onPointerEnter);
        removeListener(doc.documentElement, "pointerleave", onPointerLeave);
      }
      if (doc) removeListener(doc, "keydown", onKeyDown);
      if (handshakeTimer !== undefined && typeof env.clearTimeout === "function") {
        env.clearTimeout(handshakeTimer);
        handshakeTimer = undefined;
      }
      var disposedError = new Error("Gen UI runtime disposed");
      if (!handshakeSettled) {
        handshakeSettled = true;
        readyReject(disposedError);
      }
      pending.forEach(function (entry) {
        try {
          entry.reject(disposedError);
        } catch (_error) {
          // Ignore individual pending rejections.
        }
      });
      pending.clear();
    }

    addListener(win, "message", onMessage);
    addListener(win, "click", onAnchor);
    addListener(win, "auxclick", onAnchor);
    if (doc && doc.documentElement) {
      addListener(doc.documentElement, "pointerenter", onPointerEnter);
      addListener(doc.documentElement, "pointerleave", onPointerLeave);
    }
    if (doc) addListener(doc, "keydown", onKeyDown);

    if (initialStateError) dispatchError(initialStateError);

    /* ---------- handshake ---------- */

    var handshakeSettled = false;
    var handshakeTimer;
    var initializeRequestId;

    function clearHandshakeTimer() {
      if (handshakeTimer !== undefined && typeof env.clearTimeout === "function") {
        env.clearTimeout(handshakeTimer);
      }
      handshakeTimer = undefined;
    }

    function finishHandshakeError(error) {
      if (handshakeSettled) return;
      handshakeSettled = true;
      clearHandshakeTimer();
      if (initializeRequestId !== undefined) pending.delete(initializeRequestId);
      initializeRequestId = undefined;
      dispatchError(error);
      readyReject(error);
    }

    function validateInitializeResult(result) {
      if (!isPlainObject(result)) throw new TypeError("Invalid ui/initialize result");
      if (typeof result.protocolVersion !== "string" || result.protocolVersion.length === 0) {
        throw new TypeError("Invalid ui/initialize protocolVersion");
      }
      if (
        !isPlainObject(result.hostInfo) ||
        typeof result.hostInfo.name !== "string" ||
        typeof result.hostInfo.version !== "string"
      ) {
        throw new TypeError("Invalid ui/initialize hostInfo");
      }
      if (
        result.hostCapabilities !== undefined &&
        result.hostCapabilities !== null &&
        !isPlainObject(result.hostCapabilities)
      ) {
        throw new TypeError("Invalid ui/initialize hostCapabilities");
      }
      if (
        result.hostContext !== undefined &&
        result.hostContext !== null &&
        !isPlainObject(result.hostContext)
      ) {
        throw new TypeError("Invalid ui/initialize hostContext");
      }
    }

    if (typeof env.setTimeout === "function") {
      handshakeTimer = env.setTimeout(function () {
        handshakeTimer = undefined;
        finishHandshakeError(new Error("Gen UI handshake timed out"));
      }, HANDSHAKE_TIMEOUT_MS);
    }

    requestWithId(
      METHODS.initialize,
      {
        protocolVersion: PROTOCOL_VERSION,
        appInfo: { name: APP_INFO.name, version: APP_INFO.version },
        appCapabilities: {}
      },
      function (id) {
        initializeRequestId = id;
      }
    ).then(
      function (result) {
        if (handshakeSettled) return;
        try {
          validateInitializeResult(result);
        } catch (error) {
          finishHandshakeError(error);
          return;
        }
        try {
          applyContext(isPlainObject(result.hostContext) ? result.hostContext : {});
          notify(METHODS.initialized);
        } catch (error) {
          finishHandshakeError(error);
          return;
        }
        handshakeSettled = true;
        initializeRequestId = undefined;
        clearHandshakeTimer();
        readyResolve(result);
      },
      function (error) {
        finishHandshakeError(error);
      }
    );

    return {
      ready: ready,
      request: request,
      notify: notify,
      getState: function () {
        return state;
      },
      startContentSizeObserver: startContentSizeObserver,
      stopContentSizeObserver: stopContentSizeObserver,
      dispose: dispose
    };
  }

  /* ---------------- browser bootstrap ---------------- */

  function boot() {
    if (global.__witcodeGenUi) return;
    var win = window;
    var doc = document;
    var runtime = createGenUiRuntime({
      parent: win.parent,
      win: win,
      doc: doc,
      tweakGlobal: global,
      Element: win.Element,
      initialRaw: undefined,
      CustomEvent: win.CustomEvent,
      HTMLAnchorElement: win.HTMLAnchorElement,
      setTimeout: function (callback, delay) {
        return win.setTimeout(callback, delay);
      },
      clearTimeout: function (id) {
        win.clearTimeout(id);
      },
      requestAnimationFrame: function (callback) {
        return win.requestAnimationFrame(callback);
      },
      cancelAnimationFrame: function (id) {
        win.cancelAnimationFrame(id);
      },
      getComputedStyle: function (element) {
        return win.getComputedStyle(element);
      },
      ResizeObserver: win.ResizeObserver,
      MutationObserver: win.MutationObserver,
      getInnerWidth: function () {
        return win.innerWidth;
      },
      getInnerHeight: function () {
        return win.innerHeight;
      }
    });
    runtime.ready.then(
      function () {
        if (doc.readyState === "loading") {
          doc.addEventListener(
            "DOMContentLoaded",
            function () {
              runtime.startContentSizeObserver();
            },
            { once: true }
          );
        } else {
          runtime.startContentSizeObserver();
        }
      },
      function () {
        // Handshake errors are reported through witcode:error by the runtime.
      }
    );
    global.__witcodeGenUi = runtime;
  }

  global.__witcodeGenUiRuntime = Object.freeze({
    version: RUNTIME_VERSION,
    create: createGenUiRuntime,
    constants: Object.freeze({
      PROTOCOL_VERSION: PROTOCOL_VERSION,
      APP_INFO: APP_INFO,
      METHODS: METHODS,
      CONTEXT_KEYS: CONTEXT_KEYS,
      GLOBALS_EVENT: GLOBALS_EVENT,
      ERROR_EVENT: ERROR_EVENT,
      INITIAL_STATE_ID: INITIAL_STATE_ID,
      GEN_UI_GLOBALS_EVENT: GLOBALS_EVENT,
      GEN_UI_STATE_CONTEXT_KEY: CONTEXT_KEYS.state,
      GEN_UI_TWEAK_CONTEXT_KEY: CONTEXT_KEYS.tweaks,
      GEN_UI_STYLE_CONTEXT_KEY: CONTEXT_KEYS.styles,
      GEN_UI_STATE_METHOD: METHODS.state,
      GEN_UI_FOLLOW_UP_METHOD: METHODS.followUp,
      GEN_UI_TWEAK_METHOD: METHODS.tweak,
      GEN_UI_PRESENTATION_METHOD: METHODS.presentation,
      GEN_UI_STATE_MAX_BYTES: GEN_UI_STATE_MAX_BYTES,
      GEN_UI_INITIALIZE_METHOD: METHODS.initialize,
      GEN_UI_INITIALIZED_METHOD: METHODS.initialized,
      GEN_UI_HOST_CONTEXT_CHANGED_METHOD: METHODS.hostContextChanged,
      GEN_UI_SIZE_CHANGED_METHOD: METHODS.sizeChanged,
      GEN_UI_OPEN_LINK_METHOD: METHODS.openLink,
      GEN_UI_RESOURCE_TEARDOWN_METHOD: METHODS.resourceTeardown,
      GEN_UI_PING_METHOD: METHODS.ping,
      GEN_UI_ERROR_EVENT: ERROR_EVENT,
      GEN_UI_INITIAL_STATE_ID: INITIAL_STATE_ID
    })
  });

  if (
    typeof window !== "undefined" &&
    typeof document !== "undefined" &&
    !global.__witcodeGenUi
  ) {
    boot();
  }
})(typeof globalThis !== "undefined" ? globalThis : this);
