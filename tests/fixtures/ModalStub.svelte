<script lang="ts">
 import type {Snippet} from 'svelte';
 let {label,onClose,children}:{label:string;onClose:()=>void;children:Snippet}=$props();
</script>
<div role="dialog" tabindex="-1" aria-label={label} onclick={event=>event.stopPropagation()} onkeydown={event=>event.stopPropagation()}>
 {@render children()}
</div>
