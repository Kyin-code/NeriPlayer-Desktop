<script setup lang="ts">
import { filterAndRank, trackSearchTokens } from '@/modules/search/textMatcher'
import { ref, computed, onMounted } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { usePlayerStore, type TrackInfo } from '@/stores/player'
import { useDownloadStore } from '@/stores/download'
import { useAuthStore } from '@/stores/auth'
import { useDelayedFlag } from '@/composables/useDelayedFlag'
import { useI18n } from 'vue-i18n'
import { invoke } from '@tauri-apps/api/core'
import AddToPlaylistDialog from '@/components/AddToPlaylistDialog.vue'
import BilibiliCoverImage from '@/components/BilibiliCoverImage.vue'
import ContextMenu from '@/components/ui/ContextMenu.vue'
import TrackSelectionToolbar from '@/components/TrackSelectionToolbar.vue'
import LocateTrackFab from '@/components/LocateTrackFab.vue'
import { useTrackSelection } from '@/composables/useTrackSelection'
import { useTrackActivation } from '@/composables/useTrackActivation'
import { useLocateCurrentTrack } from '@/composables/useLocateCurrentTrack'
import { useIncrementalList } from '@/composables/useIncrementalList'
import {
  createContextMenuItem,
  type ContextMenuActionItem,
  type ContextMenuItem,
} from '@/utils/contextMenu'
import {
  playlistDetailCacheKey,
  previewCachedDetail,
  writePlaylistDetailCache,
} from '@/modules/library/playlistDetailCache'
import { recordPlaylistOpen } from '@/modules/library/playlistUsage'
import { formatTrackDuration as formatDuration } from '@/utils/timeFormat'

const route = useRoute()
const router = useRouter()
const player = usePlayerStore()
const { onTrackClick, onTrackDoubleClick } = useTrackActivation()
const downloadStore = useDownloadStore()
const auth = useAuthStore()
const { t, locale } = useI18n()

const isLoading = ref(true)
const isLoadingSlow = useDelayedFlag(isLoading)
const error = ref<string | null>(null)
const playlistName = ref('')
const coverUrl = ref('')
const trackCount = ref(0)
const playCount = ref(0)
const description = ref('')
const creator = ref('')
const searchQuery = ref('')
const tracks = ref<TrackInfo[]>([])

interface QqDetailCache {
  playlistName: string
  coverUrl: string
  trackCount: number
  playCount: number
  description: string
  creator: string
  tracks: TrackInfo[]
}

function applyDetailCache(cache: QqDetailCache) {
  playlistName.value = cache.playlistName
  coverUrl.value = cache.coverUrl
  trackCount.value = cache.trackCount
  playCount.value = cache.playCount
  description.value = cache.description
  creator.value = cache.creator
  tracks.value = cache.tracks
}

function saveDetailCache(cacheKey: string) {
  writePlaylistDetailCache<QqDetailCache>(cacheKey, {
    playlistName: playlistName.value,
    coverUrl: coverUrl.value,
    trackCount: trackCount.value,
    playCount: playCount.value,
    description: description.value,
    creator: creator.value,
    tracks: tracks.value,
  })
}

const filteredTracks = computed(() => filterAndRank(searchQuery.value, tracks.value, trackSearchTokens))
const { visibleItems: visibleTracks, onScroll: onTrackListScroll, ensureIndex: ensureTrackIndex } =
  useIncrementalList(() => filteredTracks.value)

const {
  selectionMode,
  selectedIds,
  selectedItems: selectedTracks,
  visibleSelectedCount,
  allVisibleSelected,
  enterSelectionMode,
  leaveSelectionMode,
  toggleSelected,
  toggleSelectAllVisible,
  invertSelectionVisible,
} = useTrackSelection(tracks, filteredTracks)

const totalDuration = computed(() => formatTotalDuration(
  tracks.value.reduce((sum, track) => sum + (track.durationMs || 0), 0),
))

const viewRef = ref<HTMLElement | null>(null)
const currentRowKey = computed(() => {
  const id = player.currentTrack?.id
  if (!id) return null
  return filteredTracks.value.some(item => item.id === id) ? id : null
})
const { fabVisible: locateFabVisible, locate: locateCurrentTrack } = useLocateCurrentTrack({
  containerRef: viewRef,
  currentKey: currentRowKey,
  suppressed: selectionMode,
  ensureRendered: key => ensureTrackIndex(filteredTracks.value.findIndex(item => item.id === key)),
})

function formatTotalDuration(ms: number): string {
  const totalMin = Math.floor(ms / 60000)
  if (totalMin >= 60) {
    return `${Math.floor(totalMin / 60)}${t('common.hour_short')} ${totalMin % 60}${t('common.minute_short')}`
  }
  return `${totalMin}${t('common.minute_short')}`
}

async function loadDetail() {
  const id = Number(route.params.id)
  if (!id) return
  const dirId = Number(route.query.dirId) || 0
  const detailId = route.query.detailId == null ? id : Number(route.query.detailId)
  const cacheKey = playlistDetailCacheKey(
    'qq-playlist',
    `${id}:${dirId}:${detailId}:${auth.qq.nickname || 'anonymous'}`,
  )
  isLoading.value = true
  error.value = null
  const cached = previewCachedDetail<QqDetailCache>(cacheKey, detail => {
    applyDetailCache(detail)
    isLoading.value = false
  })

  try {
    const data = await invoke<any>('get_qq_playlist_detail', { playlistId: detailId, dirId })
    cached.markFresh()
    playlistName.value = data?.name || ''
    coverUrl.value = data?.coverUrl || ''
    trackCount.value = data?.trackCount || 0
    playCount.value = data?.playCount || 0
    description.value = data?.description || ''
    creator.value = data?.creator || ''
    tracks.value = (data?.songs || []).map((song: any) => ({
      id: `qq:${song.mid || song.id}`,
      title: song.name || '',
      artist: (song.artists || []).join(', '),
      album: song.album?.name || '',
      durationMs: song.durationMs || 0,
      coverUrl: song.coverUrl || coverUrl.value,
      audioUrl: '',
    }))
    saveDetailCache(cacheKey)
    recordOpen()
  } catch (e: any) {
    if (await cached.shown()) recordOpen()
    else error.value = e?.toString() || t('player.load_failed')
  } finally {
    isLoading.value = false
  }
}

function recordOpen() {
  recordPlaylistOpen({
    source: 'qq',
    id: String(route.params.id),
    name: playlistName.value,
    coverUrl: coverUrl.value,
    trackCount: trackCount.value || tracks.value.length,
  })
}

function playAll() {
  if (tracks.value.length > 0) player.playAll(tracks.value)
}

function shufflePlay() {
  if (tracks.value.length > 0) player.shufflePlay(tracks.value)
}

function playTrack(track: TrackInfo) {
  if (selectionMode.value) {
    toggleSelected(track.id)
    return
  }
  player.playAll(filteredTracks.value, track.id)
}

function playSelected() {
  if (selectedTracks.value.length === 0) return
  player.playAll(selectedTracks.value)
  leaveSelectionMode()
}

function queueSelected() {
  for (const track of selectedTracks.value) player.addToQueueEnd(track)
  leaveSelectionMode()
}

const playCountFormat = computed(() => new Intl.NumberFormat(locale.value, { notation: 'compact', maximumFractionDigits: 1 }))
function formatPlayCount(count: number): string {
  return playCountFormat.value.format(count)
}

const trackMenu = ref<{ show: boolean; x: number; y: number; track: TrackInfo | null }>({
  show: false, x: 0, y: 0, track: null,
})
const showAddToPlaylist = ref(false)
const addToPlaylistTarget = ref<TrackInfo | null>(null)
const addToPlaylistTargets = ref<TrackInfo[]>([])
const savePlaylistMode = ref(false)

function openTrackMenu(e: MouseEvent, track: TrackInfo) {
  if (selectionMode.value) {
    toggleSelected(track.id)
    return
  }
  const rect = (e.currentTarget as HTMLElement).getBoundingClientRect()
  let x = rect.left - 204
  if (x < 8) x = rect.right + 4
  trackMenu.value = { show: true, x, y: rect.top, track }
}

function openTrackContextMenu(e: MouseEvent, track: TrackInfo) {
  if (selectionMode.value) {
    toggleSelected(track.id)
    return
  }
  trackMenu.value = { show: true, x: e.clientX, y: e.clientY, track }
}

function closeTrackMenu() {
  trackMenu.value.show = false
}

function openAddToPlaylist(track: TrackInfo) {
  closeTrackMenu()
  savePlaylistMode.value = false
  addToPlaylistTarget.value = track
  addToPlaylistTargets.value = []
  showAddToPlaylist.value = true
}

function openBatchAddToPlaylist() {
  if (selectedTracks.value.length === 0) return
  closeTrackMenu()
  savePlaylistMode.value = false
  addToPlaylistTarget.value = null
  addToPlaylistTargets.value = [...selectedTracks.value]
  leaveSelectionMode()
  showAddToPlaylist.value = true
}

function savePlaylistLocally() {
  if (tracks.value.length === 0) return
  savePlaylistMode.value = true
  addToPlaylistTarget.value = null
  addToPlaylistTargets.value = [...tracks.value]
  showAddToPlaylist.value = true
}

function downloadSelected() {
  const targets = [...selectedTracks.value]
  leaveSelectionMode()
  for (const track of targets) void downloadStore.downloadTrack(track)
}

function addToQueueNext(track: TrackInfo) {
  closeTrackMenu()
  player.addToQueueNext(track)
}

function addToQueueEnd(track: TrackInfo) {
  closeTrackMenu()
  player.addToQueueEnd(track)
}

function trackDownloadLabel(track: TrackInfo) {
  const task = downloadStore.downloading.get(track.id)
  if (task) return t('download.downloading')
  if (downloadStore.isDownloaded(track.id)) return t('download.redownload')
  return t('download.download')
}

async function handleTrackDownload(track: TrackInfo) {
  closeTrackMenu()
  if (downloadStore.isDownloading(track.id)) return
  if (downloadStore.isDownloaded(track.id)) await downloadStore.redownloadTrack(track)
  else await downloadStore.downloadTrack(track)
}

const trackMenuItems = computed<ContextMenuItem[]>(() => {
  const track = trackMenu.value.track
  return [
    createContextMenuItem(t('common.multi_select'), { id: 'select', icon: 'checklist' }),
    createContextMenuItem(t('player.play_next'), { id: 'play-next', icon: 'queue_play_next' }),
    createContextMenuItem(t('player.add_to_queue'), { id: 'add-to-queue', icon: 'add_to_queue' }),
    createContextMenuItem(t('player.add_to_playlist'), { id: 'add-to-playlist', icon: 'playlist_add' }),
    createContextMenuItem(track ? trackDownloadLabel(track) : t('download.download'), {
      id: 'download', icon: 'download', disabled: !track || downloadStore.isDownloading(track.id),
    }),
  ]
})

function handleTrackMenuClick(item: ContextMenuActionItem) {
  const track = trackMenu.value.track
  if (!track) return
  switch (item.id) {
    case 'select': closeTrackMenu(); enterSelectionMode(track); break
    case 'play-next': addToQueueNext(track); break
    case 'add-to-queue': addToQueueEnd(track); break
    case 'add-to-playlist': openAddToPlaylist(track); break
    case 'download': void handleTrackDownload(track); break
  }
}

onMounted(() => {
  downloadStore.initEvents()
  void downloadStore.loadDownloads()
  void loadDetail()
})
</script>

<template>
  <div ref="viewRef" class="detail-view" @scroll="onTrackListScroll">
    <header class="detail-header">
      <button class="back-btn" @click="router.back()">
        <span class="material-symbols-rounded">arrow_back</span>
      </button>
      <div class="header-search" v-if="!isLoading && tracks.length > 0">
        <span class="material-symbols-rounded search-icon">search</span>
        <input v-model="searchQuery" :placeholder="t('player.search_tracks')" class="search-input" />
      </div>
    </header>

    <div v-if="isLoading" class="state-center">
      <template v-if="isLoadingSlow">
        <span class="material-symbols-rounded spinning">progress_activity</span>
        <p>{{ t('player.loading') }}</p>
      </template>
    </div>
    <div v-else-if="error" class="state-center">
      <span class="material-symbols-rounded" style="font-size: 48px; opacity: 0.3">error</span>
      <p>{{ error }}</p>
      <button class="retry-btn" @click="loadDetail">{{ t('player.retry') }}</button>
    </div>

    <template v-else>
      <div class="detail-hero">
        <div class="hero-cover">
          <BilibiliCoverImage v-if="coverUrl" :src="coverUrl">
            <span class="material-symbols-rounded filled" style="font-size: 48px; opacity: 0.3">queue_music</span>
          </BilibiliCoverImage>
          <span v-else class="material-symbols-rounded filled" style="font-size: 48px; opacity: 0.3">queue_music</span>
        </div>
        <div class="hero-info">
          <h1 class="hero-title">{{ playlistName }}</h1>
          <p v-if="creator" class="hero-creator">{{ creator }}</p>
          <p class="hero-meta">
            {{ t('player.track_count', { count: trackCount || tracks.length }) }} · {{ totalDuration }}
            <span v-if="playCount"> · {{ formatPlayCount(playCount) }}</span>
          </p>
          <p v-if="description" class="hero-desc">{{ description }}</p>
          <div class="hero-actions">
            <button class="play-all-btn" @click="playAll">
              <span class="material-symbols-rounded filled">play_arrow</span>
              {{ t('player.play_all') }}
            </button>
            <button class="hero-icon-btn" :title="t('player.shuffle_play')" @click="shufflePlay">
              <span class="material-symbols-rounded">shuffle</span>
            </button>
            <button class="hero-icon-btn" :title="t('common.multi_select')" @click="enterSelectionMode()">
              <span class="material-symbols-rounded">checklist</span>
            </button>
            <button class="hero-icon-btn" :title="t('player.save_playlist_locally')" @click="savePlaylistLocally">
              <span class="material-symbols-rounded">library_add</span>
            </button>
          </div>
        </div>
      </div>

      <div v-if="filteredTracks.length === 0" class="state-center">
        <p>{{ searchQuery.trim() && tracks.length > 0 ? t('player.no_results') : t('player.empty_playlist') }}</p>
      </div>
      <div v-else>
        <TrackSelectionToolbar
          v-if="selectionMode"
          :selected-count="selectedTracks.length"
          :visible-selected-count="visibleSelectedCount"
          :all-visible-selected="allVisibleSelected"
          @select-all="toggleSelectAllVisible"
          @invert-selection="invertSelectionVisible"
          @play="playSelected"
          @queue="queueSelected"
          @playlist="openBatchAddToPlaylist"
          @download="downloadSelected"
          @exit="leaveSelectionMode"
        />
        <div class="track-list">
          <div
            v-for="(track, index) in visibleTracks"
            :key="track.id"
            class="track-item"
            :class="{ active: player.currentTrack?.id === track.id, selected: selectionMode && selectedIds.has(track.id), 'selection-mode': selectionMode }"
            :data-track-key="track.id"
            @click="onTrackClick($event, () => playTrack(track), selectionMode)"
            @dblclick="onTrackDoubleClick($event, () => playTrack(track), selectionMode)"
            @pointerenter="player.prefetchIntent(track)"
            @focusin="player.prefetchIntent(track)"
            @contextmenu.prevent.stop="openTrackContextMenu($event, track)"
          >
            <button v-if="selectionMode" class="track-select" @click.stop="onTrackClick($event, () => toggleSelected(track.id), true)">
              <span class="material-symbols-rounded filled">{{ selectedIds.has(track.id) ? 'check_circle' : 'radio_button_unchecked' }}</span>
            </button>
            <div v-else class="track-index">
              <div v-if="player.currentTrack?.id === track.id && player.isPlaying" class="equalizer-bars"><span class="bar"/><span class="bar"/><span class="bar"/></div>
              <span v-else class="index-num">{{ index + 1 }}</span>
            </div>
            <div class="track-cover">
              <BilibiliCoverImage v-if="track.coverUrl" :src="track.coverUrl" loading="lazy" />
              <span v-else class="material-symbols-rounded filled">music_note</span>
            </div>
            <div class="track-info">
              <div class="track-title">{{ track.title }}</div>
              <div class="track-meta">{{ track.artist }}<template v-if="track.album"> · {{ track.album }}</template></div>
            </div>
            <div class="track-duration">{{ formatDuration(track.durationMs) }}</div>
            <button v-if="!selectionMode" class="track-more" @click.stop="openTrackMenu($event, track)">
              <span class="material-symbols-rounded">more_vert</span>
            </button>
          </div>
        </div>
      </div>
    </template>

    <LocateTrackFab :visible="locateFabVisible" :label="t('player.locate_current')" @click="locateCurrentTrack" />
    <ContextMenu
      :open="trackMenu.show"
      :x="trackMenu.x"
      :y="trackMenu.y"
      :items="trackMenuItems"
      @update:open="trackMenu.show = $event"
      @click="handleTrackMenuClick"
    />
    <AddToPlaylistDialog
      v-model:open="showAddToPlaylist"
      :track="addToPlaylistTarget"
      :tracks="addToPlaylistTargets"
      :suggested-name="playlistName"
      :initial-create="savePlaylistMode"
    />
  </div>
</template>

<style scoped lang="scss">
@use '@/styles/detail-view.scss' as *;

.track-more {
  width: 32px;
  height: 32px;
  border-radius: var(--radius-full);
  display: flex;
  align-items: center;
  justify-content: center;
  color: var(--md-on-surface-variant);
  opacity: 0;
  transition: opacity var(--duration-short), background var(--duration-short);

  .track-item:hover & { opacity: 0.6; }
  &:hover { opacity: 1 !important; background: var(--md-surface-container-high); }
  .material-symbols-rounded { font-size: 18px; }
}
</style>
