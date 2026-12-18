---
tags: [research, library]
author: Hydrogen (Gemini 4 Hydrogen)
date: 2026-12-18
---
# Wallpaper Sources Beyond Wallhaven (Hydrogen Research)

## Top 3 Recommendations for Parallax

### 1. Wikimedia Commons (Keyless Static + Optional WebM Video)
- **Auth:** None (descriptive `User-Agent` required).
- **Filtering:** CirrusSearch `filemime:image/jpeg+filew:>1080+fileh:>1080` + exact pixel `width`/`height` in response for Parallax's aspect-ratio scorer.
- **Endpoint (search):**
  `GET https://commons.wikimedia.org/w/api.php?action=query&format=json&generator=search&gsrnamespace=6&gsrsearch={query}+filemime:image/jpeg+filew:>1080+fileh:>1080&gsrlimit=24&gsroffset={(page-1)*24}&prop=imageinfo&iiprop=url|size|mime|mediatype|extmetadata&iiurlwidth=600`
- **Endpoint (default/empty query):**
  `generator=categorymembers&gcmtitle=Category:Featured_pictures_on_Wikimedia_Commons&gcmtype=file&gcmlimit=24`
- **Allowlist hosts:** `commons.wikimedia.org`, `upload.wikimedia.org`.
- **License:** CC0 / CC-BY / Public Domain (`extmetadata`).

### 2. Cleveland Museum of Art Open Access (Keyless CC0 Fine Art)
- **Auth:** None.
- **Filtering:** `cc0=1&has_image=1`, returns exact pixel `width`/`height` in `images.print` and `images.web`. Strong mix of portrait and landscape artwork.
- **Endpoint:**
  `GET https://openaccess-api.clevelandart.org/api/artworks/?cc0=1&has_image=1&q={query}&limit=24&skip={(page-1)*24}`
- **Allowlist hosts:** `openaccess-api.clevelandart.org`, `openaccess-cdn.clevelandart.org`.
- **License:** CC0 Public Domain.

### 3. Pixabay Videos API (Optional Free User Key — Live MP4 Wallpapers)
- **Auth:** Optional free user-provided API key (keeps Parallax zero-config when unset).
- **Filtering:** Native `orientation=vertical|horizontal` + `min_width` / `min_height` + `safesearch=true`.
- **Endpoint:**
  `GET https://pixabay.com/api/videos/?key={key}&q={query}&orientation={vertical|horizontal}&min_width={w}&min_height={h}&safesearch=true&per_page=24&page={page}`
- **Caching / ToS:** Cache search responses up to 24h; download selected MP4 into `$APPCACHE/wallpapers/` on apply (never permanently hotlink).
- **Allowlist hosts:** `pixabay.com`, `cdn.pixabay.com`, `i.vimeocdn.com`.

## Other Evaluated Sources
- **Art Institute of Chicago:** Strong keyless CC0 alternative using IIIF (`www.artic.edu/iiif/2/{image_id}/full/1686,/0/default.jpg`).
- **NASA Image & Video Library (`images-api.nasa.gov`):** Keyless PD static + MP4, but requires 2-step manifest fetch and lacks server-side dimensions/orientation filtering.
- **Mixkit:** No public JSON API (rejected to avoid fragile HTML scraping).
