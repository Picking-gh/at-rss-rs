<script lang="ts">
  import Modal from "./Modal.svelte";
  import ListItem from "./ListItem.svelte";
  import type { FilterConfig } from "../types";

  interface Props {
    filter?: FilterConfig | null | undefined;
    type?: "include" | "exclude";
    update?: any;
  }

  let { filter = null, type = "include", update }: Props = $props();

  let internalFilter: FilterConfig = $state({ include: [], exclude: [] });
  let showClearConfirm = $state(false);
  let showKeywordModal = $state(false);
  let modalTitle = $state("");
  let currentKeywordValue = $state("");
  let editingKeywordType: "include" | "exclude" | null = null;
  let editingKeywordIndex: number | null = null;

  // Empty string placeholder = intentional "download nothing" for include.
  // It is only valid as the sole include entry; mixed empty groups are rejected
  // by the backend config validator.
  const NONE_PLACEHOLDER = "";

  // Reset local state whenever the filter prop changes (task switch, undo,
  // reload, etc.). Copy arrays so we don't mutate parent state in place.
  $effect(() => {
    internalFilter = {
      include: Array.isArray(filter?.include) ? [...filter.include] : [],
      exclude: Array.isArray(filter?.exclude) ? [...filter.exclude] : [],
    };
    showClearConfirm = false;
  });

  function notifyUpdate() {
    const updatedFilter: FilterConfig = {
      include: [...(internalFilter.include || [])],
      exclude: [...(internalFilter.exclude || [])],
    };
    update?.(updatedFilter);
  }

  function listFor(t: "include" | "exclude"): string[] {
    return internalFilter[t] || [];
  }

  function visibleEntries(t: "include" | "exclude" = type): { keyword: string; index: number }[] {
    const entries: { keyword: string; index: number }[] = [];
    const list = listFor(t);
    for (let i = 0; i < list.length; i++) {
      if (list[i] !== NONE_PLACEHOLDER) {
        entries.push({ keyword: list[i], index: i });
      }
    }
    return entries;
  }

  function hasNonePlaceholder(t: "include" | "exclude" = type): boolean {
    const list = internalFilter[t];
    return !!list && list.length === 1 && list[0] === NONE_PLACEHOLDER;
  }

  function clearNonePlaceholder() {
    internalFilter[type] = [];
    notifyUpdate();
  }

  function openAddKeywordModal(t: "include" | "exclude") {
    modalTitle = `Add ${t.charAt(0).toUpperCase() + t.slice(1)} Keyword`;
    currentKeywordValue = "";
    editingKeywordType = t;
    editingKeywordIndex = null;
    showKeywordModal = true;
  }

  function openEditKeywordModal(t: "include" | "exclude", index: number) {
    const list = listFor(t);
    const kw = list[index];
    if (kw === undefined || kw === NONE_PLACEHOLDER) return;
    modalTitle = `Edit ${t.charAt(0).toUpperCase() + t.slice(1)} Keyword`;
    currentKeywordValue = kw;
    editingKeywordType = t;
    editingKeywordIndex = index;
    showKeywordModal = true;
  }

  function saveKeyword() {
    const keywordValue = currentKeywordValue.trim();
    if (!keywordValue || !editingKeywordType) {
      alert("Keyword cannot be empty.");
      return;
    }

    const t = editingKeywordType;
    let list = [...listFor(t)];

    if (editingKeywordIndex !== null) {
      const originalKeyword = list[editingKeywordIndex];
      if (originalKeyword === undefined || originalKeyword === NONE_PLACEHOLDER) {
        showKeywordModal = false;
        return;
      }
      if (keywordValue === originalKeyword) {
        showKeywordModal = false;
        return;
      }
      if (list.some((kw, i) => i !== editingKeywordIndex && kw === keywordValue)) {
        alert(`Keyword "${keywordValue}" already exists.`);
        return;
      }
      list[editingKeywordIndex] = keywordValue;
    } else {
      // Adding a real keyword replaces the "download nothing" placeholder.
      if (hasNonePlaceholder(t)) {
        list = [];
      }
      if (list.includes(keywordValue)) {
        alert(`Keyword "${keywordValue}" already exists.`);
        return;
      }
      list.push(keywordValue);
    }

    internalFilter[t] = list;
    notifyUpdate();
    showKeywordModal = false;
  }

  function deleteKeyword(t: "include" | "exclude", index: number) {
    const list = listFor(t);
    const kw = list[index];
    if (kw === undefined || kw === NONE_PLACEHOLDER) return;

    if (t === "include" && visibleEntries("include").length === 1) {
      // Do not mutate anything yet; let the user choose between "download all"
      // (clear include) and "download nothing" (explicit placeholder).
      showClearConfirm = true;
      return;
    }

    if (confirm(`Delete this ${t} keyword?`)) {
      internalFilter[t] = list.filter((_, i) => i !== index);
      notifyUpdate();
    }
  }

  function confirmDownloadAll() {
    // Clearing include means "no include restriction"; exclude rules still apply.
    internalFilter.include = [];
    showClearConfirm = false;
    notifyUpdate();
  }

  function confirmDownloadNothing() {
    internalFilter.include = [NONE_PLACEHOLDER];
    showClearConfirm = false;
    notifyUpdate();
  }

  function cancelClearConfirm() {
    showClearConfirm = false;
  }
</script>

<Modal bind:showModal={showKeywordModal} title={modalTitle} close={() => (showKeywordModal = false)}>
  {#snippet body()}
    <div class="form-group">
      <label for="keyword-input">Keyword</label>
      <input type="text" id="keyword-input" bind:value={currentKeywordValue} placeholder="Enter keyword" required class="modal-input" />
    </div>
  {/snippet}
  {#snippet footer()}
    <button type="button" class="button primary-button" onclick={saveKeyword}>Save</button>
    <button type="button" class="button secondary-button" onclick={() => (showKeywordModal = false)}>Cancel</button>
  {/snippet}
</Modal>

<div class="form-section">
  {#if type === "include" && showClearConfirm}
    <div class="filter-warning">
      <p><strong>Delete the last include keyword?</strong></p>
      <p>Clearing the include filter keeps exclude rules active. Download Nothing pauses all downloads.</p>
      <div class="confirm-buttons">
        <button type="button" class="button primary-button" onclick={confirmDownloadAll}>Clear Include Filter</button>
        <button type="button" class="button danger-button" onclick={confirmDownloadNothing}>Download Nothing</button>
        <button type="button" class="button secondary-button" onclick={cancelClearConfirm}>Cancel</button>
      </div>
    </div>
  {:else if type === "include" && hasNonePlaceholder("include")}
    <div class="filter-warning">
      ⚠️ <strong>Nothing will be downloaded.</strong>
      <br/>Include filter is paused. To start downloading, clear this restriction.
      <div class="confirm-buttons" style="margin-top: 0.5rem;">
        <button type="button" class="button primary-button" onclick={clearNonePlaceholder}>Clear Include Filter</button>
      </div>
    </div>
  {:else if visibleEntries(type).length === 0}
    <p class="empty-list-message">
      No {type} keywords. {type === "include" ? "All non-excluded items will be downloaded." : ""}
    </p>
  {:else}
    <ul class="list-items keyword-list">
      {#each visibleEntries(type) as entry (entry.index)}
        <ListItem
          item={entry.keyword}
          index={entry.index}
          draggable={false}
          edit={() => openEditKeywordModal(type, entry.index)}
          del={() => deleteKeyword(type, entry.index)}
        >
          {entry.keyword}
        </ListItem>
      {/each}
    </ul>
  {/if}

  {#if !showClearConfirm && !(type === "include" && hasNonePlaceholder("include"))}
    <button type="button" class="button secondary-button add-item-button" onclick={() => openAddKeywordModal(type)}>
      Add {type === "include" ? "Include" : "Exclude"} Keyword
    </button>
  {/if}
</div>
