import { error } from '@sveltejs/kit';
import type { PageServerLoad } from './$types';
import { findGuide, guideEntries, guideList } from '#lib/server/guides.ts';

export const entries = () => guideEntries;

export const load: PageServerLoad = ({ params }) => {
	const currentGuide = findGuide(params.slug);
	if (!currentGuide) error(404, 'Guide not found');

	return { guide: currentGuide, guides: guideList };
};
