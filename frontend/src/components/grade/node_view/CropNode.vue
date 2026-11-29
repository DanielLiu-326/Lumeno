<script setup>
import { t } from "../../../i18n/index.js";
import NodeField from "./NodeField.vue";

const props = defineProps({
  node: { type: Object, required: true },
  isDark: { type: Boolean, default: false },
  cropAspect: { type: String, default: "free" },
  cropLock: { type: Boolean, default: false },
});

const emit = defineEmits(["slider", "choice", "toggle", "crop-aspect", "crop-lock"]);

function active(option) {
  return props.cropAspect === option && !props.cropLock;
}
</script>

<template>
  <div class="mb-2 flex flex-wrap gap-1">
    <button v-for="option in ['free', 'original', '1:1', '4:3', '3:2', '16:9']" :key="option" type="button"
      class="rounded px-1.5 py-0.5 text-[11px] transition"
      :class="active(option)
        ? (isDark ? 'bg-amber-400/20 text-amber-200' : 'bg-amber-200 text-amber-900')
        : (isDark ? 'bg-white/8 text-stone-300 hover:bg-white/15' : 'bg-stone-900/6 text-stone-700 hover:bg-stone-900/12')"
      @click.stop="emit('crop-aspect', option)">
      {{ t(`grade.cropAspect.${option}`) }}
    </button>
    <button type="button"
      class="rounded px-1.5 py-0.5 text-[11px] transition"
      :class="cropLock
        ? (isDark ? 'bg-amber-400/25 text-amber-100' : 'bg-amber-300 text-amber-900')
        : (isDark ? 'bg-white/8 text-amber-200 hover:bg-white/15' : 'bg-amber-100 text-amber-800 hover:bg-amber-200')"
      @click.stop="emit('crop-lock')">
      {{ t('grade.cropLock') }}
    </button>
  </div>
  <NodeField
    v-for="field in node.fields"
    :key="field.key"
    :node="node"
    :field="field"
    :is-dark="isDark"
    @slider="emit('slider', $event)"
    @choice="emit('choice', $event)"
    @toggle="emit('toggle', $event)"
  />
</template>
