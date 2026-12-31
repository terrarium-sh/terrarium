<script lang="ts">
	import { resolve } from '$app/paths';
	import { releaseTag } from '#lib/generated/version.json';
	import { copyGuideCode } from '#lib/copy-guide-code.ts';
	import PageMeta from '#lib/PageMeta.svelte';

	let { data } = $props();
</script>

<PageMeta title={`${data.guide.title} — Terrarium`} description={data.guide.description} />

<div class="page-intro">
	<p class="eyebrow">Guides</p>
	<nav aria-label="Guides">
		{#each data.guides as guide}
			<a href={resolve(`docs/${guide.slug}/`)} aria-current={guide.slug === data.guide.slug ? 'page' : undefined}>{guide.title}</a>{' '}
		{/each}
	</nav>
</div>

<p class="docs-notice">Development guide, built from the current repository. Features may differ from {releaseTag ?? 'the published release'}; consult the <a href={resolve('commands/')}>command reference</a> for the binary documented on this site.</p>

{#key data.guide.slug}
	<article class="prose" {@attach copyGuideCode}>{@html data.guide.html}</article>
{/key}
