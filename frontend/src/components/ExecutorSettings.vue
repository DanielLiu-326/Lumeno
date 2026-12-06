<script setup>
import { computed, onBeforeUnmount, onMounted, ref } from "vue";
import { t } from "../i18n/index.js";
import { httpJson, postJson } from "../utils/http";

const props = defineProps({ isDark: { type: Boolean, default: false } });
const runners = ref([]);
const local = ref({ grade: 100, ai: 100 });
const loading = ref(true);
const error = ref("");
const dragging = ref(false);
const dragKey = ref("");
const copied = ref(false);
const expanded = ref(new Set());
const renameDraft = ref({});
let timer = 0;
let copyTimer = 0;

const siteOrigin = computed(() => window.location.origin);
const command = computed(
  () => `lumeno-runner --server ${siteOrigin.value} --name runner --state-dir ~/.lumeno/runner --models ~/.lumeno/ai-models`,
);

async function copyCommand() {
  const text = command.value;
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
    } else {
      const area = document.createElement("textarea");
      area.value = text;
      area.style.position = "fixed";
      area.style.opacity = "0";
      document.body.appendChild(area);
      area.select();
      document.execCommand("copy");
      area.remove();
    }
    copied.value = true;
    window.clearTimeout(copyTimer);
    copyTimer = window.setTimeout(() => {
      copied.value = false;
    }, 1800);
  } catch {
    error.value = t("executors.copyFailed");
  }
}

const kindLabel = (kind) => kind === "grade" ? t("executors.grade") : t("executors.ai");

function rowKey(row) {
  return row.local ? `local:${row.kind}` : `${row.fingerprint}:${row.kind}`;
}

function runnerLabel(row) {
  if (row.local) return t("executors.local");
  if (row.name && row.name.trim()) return row.name;
  return `${row.kind === "ai" ? "ai-runner" : "grade-runner"}-${String(row.fingerprint || "").slice(0, 8)}`;
}

function isExpanded(row) {
  return expanded.value.has(rowKey(row));
}

function toggleExpanded(row) {
  const next = new Set(expanded.value);
  if (next.has(rowKey(row))) next.delete(rowKey(row));
  else next.add(rowKey(row));
  expanded.value = next;
}

function formatTime(seconds) {
  if (!seconds) return t("executors.never");
  try {
    return new Date(seconds * 1000).toLocaleString();
  } catch {
    return String(seconds);
  }
}

const groups = computed(() => {
  const build = (kind) => {
    const rows = runners.value.filter((runner) => runner.kind === kind);
    const localRow = {
      id: `local:${kind}`,
      local: true,
      kind,
      priority: local.value[kind] ?? 100,
      online: true,
      trusted: true,
      fingerprint: "",
      code: "",
    };
    return [localRow, ...rows].sort(
      (left, right) => right.priority - left.priority || runnerLabel(left).localeCompare(runnerLabel(right)),
    );
  };
  return { grade: build("grade"), ai: build("ai") };
});

// During a drag the list is rendered from this override so rows move with the
// pointer instead of only settling on release.
const dragOrder = ref({});
function listFor(kind) {
  return dragOrder.value[kind] || groups.value[kind];
}

async function refresh() {
  if (dragging.value || Object.keys(renameDraft.value).length) {
    window.clearTimeout(timer);
    timer = window.setTimeout(refresh, 1500);
    return;
  }
  try {
    const payload = await httpJson("/api/admin/executors");
    const data = payload.data || {};
    runners.value = Array.isArray(data.runners) ? data.runners : [];
    local.value = {
      grade: Number(data.local?.grade ?? 100),
      ai: Number(data.local?.ai ?? 100),
    };
    error.value = "";
  } catch (err) {
    error.value = err?.message || t("executors.failed");
  } finally {
    loading.value = false;
    window.clearTimeout(timer);
    timer = window.setTimeout(refresh, 3000);
  }
}

async function trust(runner) {
  try {
    await postJson("/api/admin/executors/trust", { fingerprint: runner.fingerprint });
    await refresh();
  } catch (err) {
    error.value = err?.message || t("executors.failed");
  }
}

async function remove(runner) {
  try {
    await postJson("/api/admin/executors/remove", { fingerprint: runner.fingerprint });
    await refresh();
  } catch (err) {
    error.value = err?.message || t("executors.failed");
  }
}

function startRename(row) {
  renameDraft.value = { ...renameDraft.value, [rowKey(row)]: row.name || runnerLabel(row) };
}

function cancelRename(row) {
  const next = { ...renameDraft.value };
  delete next[rowKey(row)];
  renameDraft.value = next;
}

async function saveName(row) {
  const key = rowKey(row);
  const name = String(renameDraft.value[key] || "").trim();
  if (!name) return;
  try {
    await postJson("/api/admin/executors/rename", { fingerprint: row.fingerprint, name });
    runners.value = runners.value.map((entry) =>
      entry.fingerprint === row.fingerprint ? { ...entry, name } : entry,
    );
    cancelRename(row);
    await refresh();
  } catch (err) {
    error.value = err?.message || t("executors.failed");
  }
}

function applyOrder(kind, list) {
  let priority = 1000;
  for (const row of list) {
    if (row.local) {
      local.value = { ...local.value, [kind]: priority };
    } else {
      runners.value = runners.value.map((runner) =>
        runner.fingerprint === row.fingerprint && runner.kind === kind
          ? { ...runner, priority }
          : runner,
      );
    }
    priority -= 10;
  }
  void savePriorities();
}

async function savePriorities() {
  try {
    await postJson("/api/admin/executors/priorities", {
      runners: runners.value.map((runner) => ({
        fingerprint: runner.fingerprint,
        kind: runner.kind,
        priority: runner.priority,
      })),
      local_grade: local.value.grade,
      local_ai: local.value.ai,
    });
    error.value = "";
  } catch (err) {
    error.value = err?.message || t("executors.failed");
    await refresh();
  }
}

function clearDragListeners() {
  window.removeEventListener("pointermove", onPointerMove);
  window.removeEventListener("pointerup", onPointerUp);
  window.removeEventListener("pointercancel", cancelDrag);
  dragging.value = false;
  dragKey.value = "";
  document.body.style.userSelect = "";
}

let dragState = null;

function startDrag(kind, index, event) {
  if (event.button !== 0 || event.target.closest("input, a")) return;
  event.preventDefault();
  const row = listFor(kind)[index];
  dragState = { kind, key: rowKey(row), x: event.clientX, y: event.clientY, moved: false };
  dragging.value = true;
  dragKey.value = dragState.key;
  dragOrder.value = { ...dragOrder.value, [kind]: listFor(kind).slice() };
  document.body.style.userSelect = "none";
  window.addEventListener("pointermove", onPointerMove);
  window.addEventListener("pointerup", onPointerUp);
  window.addEventListener("pointercancel", cancelDrag);
}

function onPointerMove(event) {
  if (!dragState) return;
  if (Math.hypot(event.clientX - dragState.x, event.clientY - dragState.y) > 6) {
    dragState.moved = true;
  }
  if (!dragState.moved) return;
  const target = document
    .elementFromPoint(event.clientX, event.clientY)
    ?.closest("[data-executor-row]");
  if (!target || target.dataset.executorKind !== dragState.kind) return;
  const to = Number(target.dataset.executorIndex);
  const list = dragOrder.value[dragState.kind];
  if (!list || !Number.isInteger(to) || to < 0) return;
  const from = list.findIndex((row) => rowKey(row) === dragState.key);
  if (from < 0 || from === to) return;
  const [moved] = list.splice(from, 1);
  list.splice(to, 0, moved);
  dragOrder.value = { ...dragOrder.value, [dragState.kind]: list };
}

function onPointerUp() {
  const state = dragState;
  const kind = state?.kind;
  dragState = null;
  clearDragListeners();
  if (!kind) return;
  if (state.moved) {
    const list = dragOrder.value[kind];
    if (list) applyOrder(kind, list);
  }
  const next = { ...dragOrder.value };
  delete next[kind];
  dragOrder.value = next;
}

function cancelDrag() {
  dragState = null;
  clearDragListeners();
  dragOrder.value = {};
}

onMounted(refresh);
onBeforeUnmount(() => {
  window.clearTimeout(timer);
  window.clearTimeout(copyTimer);
});
</script>

<template>
  <div class="flex flex-col gap-4">
    <div>
      <h3 class="font-display text-sm font-semibold" :class="props.isDark ? 'text-stone-100' : 'text-stone-900'">
        {{ t("executors.title") }}
      </h3>
      <p class="mt-1 text-xs" :class="props.isDark ? 'text-stone-400' : 'text-stone-500'">
        {{ t("executors.hint") }}
      </p>
    </div>

    <div class="rounded-xl border app-surface p-3" :class="props.isDark ? 'border-stone-700' : 'border-stone-200'">
      <p class="text-xs font-semibold" :class="props.isDark ? 'text-stone-200' : 'text-stone-800'">{{ t("executors.addTitle") }}</p>
      <p class="mt-1 text-xs" :class="props.isDark ? 'text-stone-500' : 'text-stone-500'">{{ t("executors.addHint") }}</p>
      <div class="mt-3">
        <div class="mb-1 flex items-center justify-between gap-2">
          <span class="text-[11px] font-medium" :class="props.isDark ? 'text-stone-300' : 'text-stone-600'">{{ t("executors.allFeatures") }}</span>
          <button type="button" class="rounded-md px-2 py-1 text-[11px] font-medium"
            :class="props.isDark ? 'bg-stone-800 text-stone-200 hover:bg-stone-700' : 'bg-stone-100 text-stone-700 hover:bg-stone-200'"
            @click="copyCommand">
            {{ copied ? t("executors.copied") : t("executors.copy") }}
          </button>
        </div>
        <code class="block select-all overflow-x-auto rounded-lg bg-black/20 px-2.5 py-2 font-mono text-[11px] leading-relaxed" :class="props.isDark ? 'text-stone-300' : 'text-stone-700'">{{ command }}</code>
        <p class="mt-1.5 text-[11px]" :class="props.isDark ? 'text-stone-500' : 'text-stone-500'">{{ t("executors.featuresHint") }}</p>
      </div>
    </div>

    <p v-if="error" class="rounded-lg bg-rose-500/10 px-3 py-2 text-xs text-rose-500">{{ error }}</p>

    <div v-for="kind in ['grade', 'ai']" :key="kind" class="rounded-xl border app-surface p-3"
      :class="props.isDark ? 'border-stone-700' : 'border-stone-200'">
      <div class="mb-2 flex items-center justify-between">
        <p class="text-xs font-semibold uppercase tracking-wide" :class="props.isDark ? 'text-stone-300' : 'text-stone-600'">
          {{ kindLabel(kind) }}
        </p>
        <span class="text-[11px]" :class="props.isDark ? 'text-stone-500' : 'text-stone-400'">
          {{ t("executors.priorityHint") }}
        </span>
      </div>
      <ul class="flex flex-col gap-1.5">
        <li
          v-for="(row, index) in listFor(kind)"
          :key="rowKey(row)"
          :data-executor-row="true"
          :data-executor-kind="kind"
          :data-executor-index="index"
          class="rounded-lg border text-sm transition-all"
          :class="[
            props.isDark ? 'border-stone-700 bg-stone-900/40' : 'border-stone-200 bg-white/50',
            dragging && dragKey === rowKey(row) ? 'opacity-70 ring-2 ring-amber-400/70 shadow-lg' : '',
            dragging ? '' : 'transition-shadow',
          ]"
        >
          <div class="flex items-center gap-3 px-3 py-2">
            <button
              type="button"
              class="cursor-grab touch-none rounded p-0.5 text-stone-400 active:cursor-grabbing"
              :title="t('executors.dragHint')"
              @pointerdown.stop="startDrag(kind, index, $event)"
            >
              <svg class="h-4 w-4" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><circle cx="7" cy="5" r="1.2"/><circle cx="13" cy="5" r="1.2"/><circle cx="7" cy="10" r="1.2"/><circle cx="13" cy="10" r="1.2"/><circle cx="7" cy="15" r="1.2"/><circle cx="13" cy="15" r="1.2"/></svg>
            </button>
            <span class="w-5 text-center text-xs tabular-nums" :class="props.isDark ? 'text-stone-500' : 'text-stone-400'">{{ index + 1 }}</span>
            <button
              v-if="!row.local"
              type="button"
              class="min-w-0 flex-1 truncate text-left font-medium"
              :title="row.name || row.fingerprint"
              @click="toggleExpanded(row)"
            >
              {{ runnerLabel(row) }}
            </button>
            <span v-else class="min-w-0 flex-1 truncate font-medium" :title="runnerLabel(row)">{{ runnerLabel(row) }}</span>
            <span v-if="!row.local && row.trusted" class="rounded-full px-2 py-0.5 text-[10px]"
              :class="row.online ? 'bg-emerald-500/15 text-emerald-500' : 'bg-stone-500/15 text-stone-400'">
              {{ row.online ? t("executors.online") : t("executors.offline") }}
            </span>
            <span v-else-if="!row.local" class="rounded-full bg-amber-500/15 px-2 py-0.5 text-[10px] text-amber-500">{{ t("executors.pending") }}</span>
            <button
              v-if="!row.local"
              type="button"
              class="rounded p-1 text-stone-400 hover:bg-black/5"
              :title="isExpanded(row) ? t('executors.hideDetails') : t('executors.details')"
              @click.stop="toggleExpanded(row)"
            >
              <svg class="h-4 w-4 transition-transform" :class="isExpanded(row) ? 'rotate-180' : ''" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><path d="M5.3 7.7a1 1 0 0 1 1.4 0L10 11l3.3-3.3a1 1 0 1 1 1.4 1.4l-4 4a1 1 0 0 1-1.4 0l-4-4a1 1 0 0 1 0-1.4Z"/></svg>
            </button>
            <button
              v-if="!row.local"
              type="button"
              class="rounded-md px-2 py-1 text-[11px] font-medium"
              :class="row.trusted
                ? (props.isDark ? 'text-rose-300 hover:bg-stone-800' : 'text-rose-700 hover:bg-rose-50')
                : (props.isDark ? 'bg-emerald-500/15 text-emerald-300 hover:bg-emerald-500/25' : 'bg-emerald-100 text-emerald-800 hover:bg-emerald-200')"
              @click.stop="row.trusted ? remove(row) : trust(row)"
            >
              {{ row.trusted ? t("executors.remove") : t("executors.trust") }}
            </button>
          </div>

          <div v-if="isExpanded(row)" class="border-t px-3 py-2.5 text-xs" :class="props.isDark ? 'border-stone-700/70' : 'border-stone-200'">
            <dl class="grid grid-cols-[7.5rem_minmax(0,1fr)] gap-x-3 gap-y-1.5">
              <dt class="opacity-60">{{ t("executors.fingerprint") }}</dt>
              <dd class="break-all font-mono">{{ row.fingerprint }}</dd>
              <dt class="opacity-60">{{ t("executors.ip") }}</dt>
              <dd class="font-mono">{{ row.ip || t("executors.unknownIp") }}</dd>
              <dt class="opacity-60">{{ t("executors.joined") }}</dt>
              <dd>{{ formatTime(row.created_at) }}</dd>
              <dt class="opacity-60">{{ t("executors.lastSeen") }}</dt>
              <dd>{{ formatTime(row.last_seen) }}</dd>
              <dt class="opacity-60">{{ t("executors.capabilities") }}</dt>
              <dd class="break-all font-mono">{{ (row.capabilities || []).join(", ") || "—" }}</dd>
              <dt v-if="row.model_revision" class="opacity-60">{{ t("executors.modelRevision") }}</dt>
              <dd v-if="row.model_revision" class="break-all font-mono">{{ row.model_revision }}</dd>
            </dl>
            <div class="mt-3 flex items-center gap-2">
              <input
                v-model="renameDraft[rowKey(row)]"
                class="min-w-0 flex-1 rounded-md border px-2 py-1 text-xs"
                :class="props.isDark ? 'border-stone-600 bg-stone-900 text-stone-100' : 'border-stone-300 bg-white text-stone-800'"
                :placeholder="t('executors.namePlaceholder')"
                @keydown.enter.prevent="saveName(row)"
                @keydown.esc.prevent="cancelRename(row)"
              />
              <button
                type="button"
                class="rounded-md px-2 py-1 text-[11px] font-medium"
                :class="props.isDark ? 'bg-white/10 hover:bg-white/15' : 'bg-stone-200 hover:bg-stone-300'"
                @click.stop="renameDraft[rowKey(row)] === undefined ? startRename(row) : saveName(row)"
              >
                {{ renameDraft[rowKey(row)] === undefined ? t("executors.rename") : t("executors.save") }}
              </button>
              <button
                v-if="renameDraft[rowKey(row)] !== undefined"
                type="button"
                class="rounded-md px-2 py-1 text-[11px] opacity-70"
                @click.stop="cancelRename(row)"
              >
                {{ t("executors.cancel") }}
              </button>
            </div>
          </div>
        </li>
      </ul>
    </div>

    <div v-if="runners.some((runner) => !runner.trusted)" class="rounded-xl border border-amber-500/30 bg-amber-500/5 p-3">
      <p class="text-xs font-semibold" :class="props.isDark ? 'text-amber-200' : 'text-amber-800'">{{ t("executors.pendingTitle") }}</p>
      <div v-for="runner in runners.filter((item) => !item.trusted)" :key="`pending-${rowKey(runner)}`" class="mt-2 rounded-lg bg-black/5 p-2 text-xs">
        <p class="font-medium">{{ runnerLabel(runner) }} · {{ kindLabel(runner.kind) }}</p>
        <p class="mt-1 break-all font-mono opacity-75">{{ runner.fingerprint }}</p>
        <p class="mt-1 opacity-75">{{ t("executors.code") }}: <span class="font-mono text-base font-semibold">{{ runner.code }}</span></p>
      </div>
    </div>

    <p v-if="loading" class="text-xs opacity-60">{{ t("executors.loading") }}</p>
  </div>
</template>
