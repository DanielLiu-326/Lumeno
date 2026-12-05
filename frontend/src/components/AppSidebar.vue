<script setup>
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { IconFolder, IconAlbum, IconGear, IconCalendarDay, IconHome, IconSparkles, IconPower, IconChevronLeft, IconChevronRight, IconTasks, IconBell } from "../utils/icons";
import { t } from "../i18n/index.js";

const props = defineProps({
  isDark: {
    type: Boolean,
    default: false,
  },
  username: {
    type: String,
    required: true,
  },
  avatar: {
    type: String,
    default: null,
  },
  activeTab: {
    type: String,
    default: "dashboard",
  },
  collapsed: {
    type: Boolean,
    default: false,
  },
  activeTaskCount: { type: Number, default: 0 },
  unreadNotificationCount: { type: Number, default: 0 },
  taskPieStyle: { type: Object, default: () => ({}) },
});

const emit = defineEmits(["switch-tab", "logout", "open-account", "toggle-collapse", "open-tasks", "open-notifications"]);

const menuOpen = ref(false);
const avatarCircleRef = ref(null);
const cardStyle = ref({});
const avatarLetter = computed(() => (props.username ? props.username[0].toUpperCase() : "?"));
const avatarFailed = ref(false);
const showAvatarImg = computed(() => Boolean(props.avatar) && !avatarFailed.value);
watch(() => props.avatar, () => { avatarFailed.value = false; });

function placeCard() {
  const el = avatarCircleRef.value;
  if (!el) return;
  const rect = el.getBoundingClientRect();
  const width = 220;
  const left = rect.right + 4;
  const top = Math.max(8, Math.min(rect.top, window.innerHeight - 8));
  cardStyle.value = {
    position: "fixed",
    left: `${left}px`,
    top: `${top}px`,
    width: `${width}px`,
    zIndex: 80,
  };
}

async function toggleMenu() {
  menuOpen.value = !menuOpen.value;
  if (menuOpen.value) {
    await nextTick();
    placeCard();
  }
}

function openSettings() {
  menuOpen.value = false;
  emit("open-account");
}

function logout() {
  menuOpen.value = false;
  emit("logout");
}

function onDocumentClick(event) {
  const target = event.target;
  if (!(target instanceof HTMLElement)) return;
  if (!target.closest("[data-user-menu]")) {
    menuOpen.value = false;
  }
}

function onDocumentKeydown(event) {
  if (event.key === "Escape") {
    menuOpen.value = false;
  }
}

onMounted(() => {
  document.addEventListener("click", onDocumentClick);
  document.addEventListener("keydown", onDocumentKeydown);
  window.addEventListener("resize", placeCard);
});
onBeforeUnmount(() => {
  document.removeEventListener("click", onDocumentClick);
  document.removeEventListener("keydown", onDocumentKeydown);
  window.removeEventListener("resize", placeCard);
});

const tabs = computed(() => [
  { key: "dashboard", label: t("nav.dashboard"), icon: IconHome },
  { key: "albums", label: t("nav.albums"), icon: IconAlbum },
  { key: "files", label: t("nav.files"), icon: IconFolder },
  { key: "on_this_day", label: t("nav.on_this_day"), icon: IconCalendarDay },
  { key: "daily_picks", label: t("nav.daily_picks"), icon: IconSparkles },
]);
</script>

<template>
  <aside class="app-frost-sidebar app-split-r relative z-10 flex h-full flex-col transition-[width] duration-200"
    :class="collapsed ? 'w-16' : 'w-56'">
    <button
      type="button"
      class="absolute right-1.5 top-1.5 z-20 inline-flex h-8 w-8 items-center justify-center rounded-lg transition"
      :class="props.isDark ? 'text-stone-500 hover:bg-white/10 hover:text-stone-200' : 'text-stone-400 hover:bg-stone-900/8 hover:text-stone-700'"
      :title="collapsed ? t('topbar.expandSidebar') : t('topbar.collapseSidebar')"
      @click.stop="emit('toggle-collapse')"
    >
      <IconChevronRight v-if="collapsed" class="h-4 w-4" />
      <IconChevronLeft v-else class="h-4 w-4" />
    </button>

    <!-- Avatar / user section -->
    <div class="app-split-b" :class="collapsed ? 'px-2 pb-3 pt-10' : 'px-4 py-6'" data-user-menu>
      <button
        type="button"
        class="flex w-full flex-col items-center gap-3 rounded-2xl p-1 outline-none transition"
        :title="username"
        :aria-expanded="menuOpen"
        :aria-haspopup="true"
        @click.stop="toggleMenu"
      >
        <div
          ref="avatarCircleRef"
          class="overflow-hidden rounded-full ring-offset-2"
          :class="[
            collapsed ? 'h-10 w-10' : 'h-14 w-14',
            showAvatarImg ? '' : 'flex items-center justify-center bg-gradient-to-br from-amber-500 to-orange-600 text-xl font-bold text-white',
            menuOpen
              ? (props.isDark ? 'ring-2 ring-amber-400' : 'ring-2 ring-amber-500')
              : 'hover:ring-2 hover:ring-amber-400/70',
          ]"
        >
          <img v-if="showAvatarImg" :src="`/api/avatar/${avatar}`" alt="" class="h-full w-full object-cover" @error="avatarFailed = true" />
          <span v-else>{{ avatarLetter }}</span>
        </div>
        <span v-if="!collapsed" class="text-sm font-medium" :class="props.isDark ? 'text-stone-100' : 'text-stone-800'">{{ username }}</span>
      </button>
    </div>

    <Teleport to="body">
      <Transition name="app-dropdown" :duration="{ enter: 300, leave: 200 }">
      <div
        v-if="menuOpen"
        data-user-menu
        class="app-dropdown-surface app-frost overflow-hidden rounded-2xl app-card p-2"
        :style="cardStyle"
        @click.stop
      >
        <div class="flex items-center gap-3 rounded-xl px-2 py-2.5">
          <div
            class="h-10 w-10 shrink-0 overflow-hidden rounded-full"
            :class="showAvatarImg ? '' : 'flex items-center justify-center bg-gradient-to-br from-amber-500 to-orange-600 text-sm font-bold text-white'"
          >
            <img v-if="showAvatarImg" :src="`/api/avatar/${avatar}`" alt="" class="h-full w-full object-cover" @error="avatarFailed = true" />
            <span v-else>{{ avatarLetter }}</span>
          </div>
          <p class="min-w-0 truncate text-sm font-semibold" :class="props.isDark ? 'text-stone-100' : 'text-stone-800'">
            {{ username }}
          </p>
        </div>
        <div class="my-1 h-px" :class="props.isDark ? 'bg-stone-700' : 'bg-stone-200'"></div>
        <button
          type="button"
          class="flex w-full items-center gap-2.5 rounded-xl px-3 py-2.5 text-left text-sm font-medium transition"
          :class="props.isDark ? 'text-stone-200 hover:bg-stone-800' : 'text-stone-700 hover:bg-stone-100'"
          @click="openSettings"
        >
          <IconGear class="h-4 w-4 shrink-0" />
          {{ t('nav.settings') }}
        </button>
        <button
          type="button"
          class="flex w-full items-center gap-2.5 rounded-xl px-3 py-2.5 text-left text-sm font-medium transition"
          :class="props.isDark ? 'text-rose-300 hover:bg-stone-800' : 'text-rose-700 hover:bg-rose-50'"
          @click="logout"
        >
          <IconPower class="h-4 w-4 shrink-0" />
          {{ t('topbar.logout') }}
        </button>
      </div>
      </Transition>
    </Teleport>

    <!-- Tabs -->
    <nav class="flex-1 py-4" :class="collapsed ? 'px-2' : 'px-3'">
      <button
        v-for="tab in tabs"
        :key="tab.key"
        class="flex w-full items-center rounded-xl py-2.5 text-sm font-medium transition"
        :class="[
          collapsed ? 'justify-center px-0' : 'gap-3 px-3',
          activeTab === tab.key ? (props.isDark ? 'bg-amber-500/15 text-amber-200' : 'bg-amber-100/70 text-amber-900') : (props.isDark ? 'text-stone-300 hover:bg-stone-800 hover:text-stone-100' : 'text-stone-600 hover:bg-stone-200 hover:text-stone-800'),
        ]"
        :title="collapsed ? tab.label : undefined"
        @click="emit('switch-tab', tab.key)"
      >
        <component :is="tab.icon" class="h-5 w-5 shrink-0" />
        <span v-if="!collapsed">{{ tab.label }}</span>
      </button>
    </nav>

    <!-- Background tasks / notifications: only while the top bar is folded away. -->
    <Transition name="sidebar-drawer">
    <div v-if="collapsed" class="sidebar-drawer border-t px-2 py-2" :class="props.isDark ? 'border-stone-800' : 'border-stone-200/60'">
      <button
        type="button"
        class="flex w-full items-center rounded-xl py-2.5 text-sm font-medium transition"
        :class="collapsed ? 'justify-center px-0' : 'gap-3 px-3'"
        :title="t('topbar.tasks')"
        @click.stop="emit('open-tasks')"
      >
        <span v-if="activeTaskCount > 0" class="relative flex h-6 w-6 items-center justify-center rounded-full" :style="taskPieStyle">
          <span class="h-3.5 w-3.5 rounded-full" :class="props.isDark ? 'bg-stone-900' : 'bg-[#f6efe6]'"></span>
        </span>
        <IconTasks v-else class="h-5 w-5 shrink-0" />
        <span v-if="!collapsed" class="min-w-0 flex-1 truncate text-left">{{ t('topbar.tasks') }}</span>
        <span v-if="activeTaskCount > 0" class="inline-flex min-w-5 items-center justify-center rounded-full bg-rose-600 px-1.5 py-0.5 text-[10px] font-semibold text-white">{{ activeTaskCount }}</span>
      </button>
      <button
        type="button"
        class="mt-1 flex w-full items-center rounded-xl py-2.5 text-sm font-medium transition"
        :class="collapsed ? 'justify-center px-0' : 'gap-3 px-3'"
        :title="t('topbar.notifications')"
        @click.stop="emit('open-notifications')"
      >
        <IconBell class="h-5 w-5 shrink-0" />
        <span v-if="!collapsed" class="min-w-0 flex-1 truncate text-left">{{ t('topbar.notifications') }}</span>
        <span v-if="unreadNotificationCount > 0" class="inline-flex min-w-5 items-center justify-center rounded-full bg-rose-600 px-1.5 py-0.5 text-[10px] font-semibold text-white">{{ unreadNotificationCount }}</span>
      </button>
    </div>
    </Transition>

    <!-- Settings button -->
    <div class="border-t px-3 py-3" :class="props.isDark ? 'border-stone-800' : 'border-stone-200/60'">
      <button
        class="flex w-full items-center rounded-xl py-2.5 text-sm font-medium transition"
        :class="[
          collapsed ? 'justify-center px-0' : 'gap-3 px-3',
          activeTab === 'settings' ? (props.isDark ? 'bg-amber-500/15 text-amber-200' : 'bg-amber-100/70 text-amber-900') : (props.isDark ? 'text-stone-300 hover:bg-stone-800 hover:text-stone-100' : 'text-stone-600 hover:bg-stone-200 hover:text-stone-800'),
        ]"
        :title="collapsed ? t('nav.settings') : undefined"
        @click="emit('switch-tab', 'settings')"
      >
        <IconGear class="h-5 w-5 shrink-0" />
        <span v-if="!collapsed">{{ t('nav.settings') }}</span>
      </button>
    </div>
  </aside>
</template>

<style scoped>
.sidebar-drawer {
    max-height: 9rem;
    overflow: hidden;
}
.sidebar-drawer-enter-active,
.sidebar-drawer-leave-active {
    transition: max-height 220ms ease, opacity 180ms ease, transform 220ms ease;
}
.sidebar-drawer-enter-from,
.sidebar-drawer-leave-to {
    max-height: 0;
    opacity: 0;
    transform: translateY(10px);
}
.sidebar-drawer-enter-to,
.sidebar-drawer-leave-from {
    max-height: 9rem;
    opacity: 1;
    transform: translateY(0);
}
</style>
