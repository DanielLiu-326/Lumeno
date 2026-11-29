<script setup>
import { computed, ref, watch } from "vue";

const props = defineProps({
  src: { type: String, default: "" },
  caption: { type: String, default: "" },
  isDark: { type: Boolean, default: false },
  hdr: { type: Boolean, default: false },
  hdrTransfer: { type: String, default: "pq" },
  histogram: { type: Object, default: null },
});

const canvas = ref(null);
const showHdr = computed(() => Boolean(props.histogram?.hdr ?? props.hdr));
const hdrMarker = computed(() => {
  const max = Number(props.histogram?.max_value);
  if (Number.isFinite(max) && max > 0) {
    return `${((Number(props.histogram?.reference_white ?? 1) / max) * 100).toFixed(2)}%`;
  }
  return props.hdrTransfer === "hlg" ? "69.69%" : "58.07%";
});
let token = 0;
let loaded = null;

watch(
  () => [props.src, props.histogram, props.hdr, props.hdrTransfer],
  ([src]) => {
    if (props.histogram?.channels?.length >= 3) {
      loaded = null;
      drawHistogram(props.histogram);
      return;
    }
    if (!src) {
      loaded = null;
      clear();
      return;
    }
    if (loaded && loaded.src === src) {
      drawImage(loaded);
      return;
    }
    const current = ++token;
    const image = new Image();
    image.onload = () => {
      if (current !== token) return;
      loaded = image;
      drawImage(image);
    };
    image.src = src;
  },
  { immediate: true },
);

function clear() {
  const el = canvas.value;
  if (!el) return;
  el.getContext("2d").clearRect(0, 0, el.width, el.height);
}

function canvasTarget() {
  const el = canvas.value;
  if (!el) return null;
  const width = el.clientWidth || 280;
  const height = el.clientHeight || 112;
  const ratio = window.devicePixelRatio || 1;
  el.width = Math.round(width * ratio);
  el.height = Math.round(height * ratio);
  const ctx = el.getContext("2d");
  ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
  ctx.clearRect(0, 0, width, height);
  return { ctx, width, height };
}

function drawHistogram(histogram) {
  const target = canvasTarget();
  if (!target) return;
  const bins = histogram.channels.slice(0, 3).map((channel) => {
    const values = Float32Array.from(channel || []);
    smooth(values);
    return values;
  });
  drawBins(target.ctx, target.width, target.height, bins);
}

function drawImage(image) {
  const target = canvasTarget();
  if (!target) return;
  const sample = document.createElement("canvas");
  sample.width = 256;
  sample.height = 144;
  const sampleCtx = sample.getContext("2d", { willReadFrequently: true });
  sampleCtx.drawImage(image, 0, 0, sample.width, sample.height);
  const data = sampleCtx.getImageData(0, 0, sample.width, sample.height).data;
  const bins = [new Float32Array(256), new Float32Array(256), new Float32Array(256)];
  for (let i = 0; i < data.length; i += 4) {
    bins[0][data[i]] += 1;
    bins[1][data[i + 1]] += 1;
    bins[2][data[i + 2]] += 1;
  }
  for (const channel of bins) smooth(channel);
  drawBins(target.ctx, target.width, target.height, bins);
}

function drawBins(ctx, width, height, bins) {
  let max = 1;
  for (const channel of bins) {
    for (const value of channel) if (value > max) max = value;
  }
  const colors = ["rgba(220,38,38,0.45)", "rgba(22,163,74,0.4)", "rgba(37,99,235,0.4)"];
  bins.forEach((channel, index) => {
    ctx.beginPath();
    ctx.moveTo(0, height);
    for (let x = 0; x < channel.length; x += 1) {
      const px = (x / (channel.length - 1)) * width;
      const py = height - (channel[x] / max) * (height - 6);
      ctx.lineTo(px, py);
    }
    ctx.lineTo(width, height);
    ctx.closePath();
    ctx.fillStyle = colors[index];
    ctx.fill();
  });
}

function smooth(values) {
  if (!values.length) return;
  const copy = Float32Array.from(values);
  for (let i = 0; i < values.length; i += 1) {
    let sum = 0;
    let count = 0;
    for (let k = -2; k <= 2; k += 1) {
      const j = i + k;
      if (j < 0 || j >= copy.length) continue;
      sum += copy[j];
      count += 1;
    }
    values[i] = sum / count;
  }
}
</script>

<template>
  <div class="app-split-b shrink-0">
    <div class="relative">
      <canvas ref="canvas" class="block h-28 w-full"></canvas>
      <div v-if="showHdr" class="pointer-events-none absolute inset-y-0 right-0" :style="{ left: hdrMarker }">
        <div class="absolute inset-y-0 left-0 right-0" :class="isDark ? 'bg-amber-300/10' : 'bg-amber-700/10'"></div>
        <div class="absolute inset-y-0 left-0 w-px border-l border-dashed" :class="isDark ? 'border-amber-300/90' : 'border-amber-700/80'"></div>
        <span class="absolute left-1 top-1 rounded px-1 text-[10px] font-semibold"
          :class="isDark ? 'bg-stone-900/70 text-amber-300' : 'bg-white/70 text-amber-800'">HDR</span>
      </div>
    </div>
    <p class="truncate px-3 pb-2 text-center text-[11px]" :class="isDark ? 'text-stone-400' : 'text-stone-500'">{{ caption }}</p>
  </div>
</template>
