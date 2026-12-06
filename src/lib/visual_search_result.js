export function normalizeVisualSearchResult(item) {
  const metadata = item.metadata || {};
  const id = item.screenshot_id ?? metadata.screenshot_id ?? item.id;
  return { ...item, id, screenshot_id: id,
    image_path: item.image_path || metadata.image_path || item.path,
    process_name: item.process_name || metadata.process_name,
    window_title: item.window_title || metadata.window_title,
    created_at: item.created_at || metadata.created_at || (metadata.timestamp > 0 ? metadata.timestamp : null),
    category: item.category || metadata.category || null };
}
