#![no_std]
use aidoku::{
	Chapter, HomeComponent, HomeComponentValue, HomeLayout, Manga, MangaWithChapter, Result,
	Source,
	alloc::{String, Vec},
	helpers::{string::StripPrefixOrSelf, uri::QueryParameters},
	imports::{
		html::{Document, Element},
		net::Request,
		std::sleep,
	},
	prelude::*,
};
use core::cell::RefCell;
use madara::{
	Impl, Madara, Params,
	helpers::{ElementImageAttr, find_first_f32, parse_chapter_date},
};

const BASE_URL: &str = "https://manhuaus.club";

/// The User-Agent is left to the app. If the site puts up a Cloudflare
/// challenge, the app solves it in a WebView with its own UA, and an override
/// that doesn't match the WebKit engine makes the check loop.
struct ManhuaUS {
	/// Old title slug to new series id, or `None` when there was no match. The app
	/// migrates every chapter separately, so this keeps it to one search per series.
	migrated: RefCell<Vec<(String, Option<String>)>>,
}

impl Impl for ManhuaUS {
	fn new() -> Self {
		Self {
			migrated: RefCell::new(Vec::new()),
		}
	}

	fn params(&self) -> Params {
		Params {
			base_url: BASE_URL.into(),
			use_new_chapter_endpoint: true,
			// The website does not flag the content type of entries.
			filter_non_manga_items: false,
			// Series pages use a custom layout instead of the stock Madara one.
			details_title_selector: "h1.htitle".into(),
			details_cover_selector: ".hposter img".into(),
			details_description_selector: "#syn".into(),
			details_tag_selector: ".hchips a.chip".into(),
			details_status_selector: ".htag--status".into(),
			..Default::default()
		}
	}

	fn get_home(&self, params: &Params) -> Result<HomeLayout> {
		let html = self
			.modify_request(params, Request::get(BASE_URL)?)?
			.html()?;
		Ok(parse_home(&html, params))
	}

	/// Move a key from manhuaus.com to manhuaus.club.
	///
	/// The old site used title slugs (`/manga/magic-emperor/chapter-5/`) and the new
	/// one uses ids that are mostly random (`/manga/zkamtou9usaizkr/chapter-5/`), so
	/// the id has to be looked up by title. Chapter segments are the same on both.
	///
	/// Fails when there is no certain match: the app then keeps the old key, which
	/// leaves the library entry and its history intact.
	fn handle_id_migration(&self, params: &Params, id: String) -> Result<String> {
		let prefix = format!("/{}/", params.source_path);
		let path = id.strip_prefix_or_self(&prefix).trim_matches('/');
		let (slug, chapter) = path.split_once('/').unwrap_or((path, ""));

		let cached = self
			.migrated
			.borrow()
			.iter()
			.find(|(old, _)| old == slug)
			.map(|(_, new)| new.clone());
		let new = match cached {
			Some(new) => new,
			None => {
				// Failed searches are cached too, so a series and its chapters always
				// end up on the same key.
				let new = self.find_series_id(params, slug).ok().flatten();
				self.migrated.borrow_mut().push((slug.into(), new.clone()));
				new
			}
		};
		let Some(new) = new else {
			bail!("No match for {slug}");
		};
		Ok(if chapter.is_empty() {
			format!("{prefix}{new}/")
		} else {
			format!("{prefix}{new}/{chapter}/")
		})
	}
}

impl ManhuaUS {
	/// Look up the series whose title gives the old slug. Returns nothing unless
	/// exactly one title matches.
	fn find_series_id(&self, params: &Params, slug: &str) -> Result<Option<String>> {
		// WordPress treats a search of more than nine words as one exact phrase, which
		// a title with punctuation never matches.
		let words = slug.split('-').take(9).collect::<Vec<_>>().join(" ");
		let found = self.search_with_retry(params, slug, &words)?;
		if found.is_some() {
			return Ok(found);
		}
		// The slug lost its apostrophes and the site's search won't match "heros" to
		// "Hero's". It does match partial words, so cut the endings that could have
		// followed an apostrophe ("heros" > "hero") and search again.
		let trimmed = words
			.split(' ')
			.map(|word| {
				["ll", "ve", "re", "s", "m", "t", "d"]
					.iter()
					.find_map(|ending| word.strip_suffix(ending))
					.filter(|stem| !stem.is_empty())
					.unwrap_or(word)
			})
			.collect::<Vec<_>>()
			.join(" ");
		if trimmed == words {
			return Ok(None);
		}
		self.search_with_retry(params, slug, &trimmed)
	}

	/// Retry failed searches, because the app only offers a migration once and a
	/// series missed through a brief network fault or the site's rate limit (429)
	/// would stay on its dead key.
	fn search_with_retry(
		&self,
		params: &Params,
		slug: &str,
		query: &str,
	) -> Result<Option<String>> {
		let mut result = self.search_for_slug(params, slug, query);
		for delay in [2, 8] {
			if result.is_ok() {
				break;
			}
			sleep(delay);
			result = self.search_for_slug(params, slug, query);
		}
		result
	}

	/// Search once and pick the only result whose title gives the slug.
	fn search_for_slug(&self, params: &Params, slug: &str, query: &str) -> Result<Option<String>> {
		let mut qs = QueryParameters::new();
		qs.push("s", Some(query));
		qs.push("post_type", Some("wp-manga"));
		let response = self
			.modify_request(params, Request::get(format!("{BASE_URL}/?{qs}"))?)?
			.send()?;
		if response.status_code() != 200 {
			bail!("Search failed");
		}
		let html = response.get_html()?;

		let prefix = format!("{BASE_URL}/{}/", params.source_path);
		let mut ids = html
			.select(".c-tabs-item__content .post-title a")
			.into_iter()
			.flatten()
			.filter(|link| link.text().is_some_and(|title| slugify(&title) == slug))
			.filter_map(|link| {
				let url = link.attr("abs:href")?;
				Some(String::from(url.strip_prefix(&prefix)?.trim_matches('/')))
			});
		Ok(match (ids.next(), ids.next()) {
			(Some(id), None) => Some(id),
			_ => None,
		})
	}
}

/// Build a slug the way WordPress does: apostrophes vanish ("I'm" > "im") and any
/// other run of punctuation or spaces becomes one hyphen.
fn slugify(title: &str) -> String {
	let mut slug = String::new();
	for c in title.to_lowercase().chars() {
		if c.is_ascii_alphanumeric() {
			slug.push(c);
		} else if !matches!(c, '\'' | '’' | '‘') && !slug.is_empty() && !slug.ends_with('-') {
			slug.push('-');
		}
	}
	slug.trim_end_matches('-').into()
}

/// Build the home layout from the site's custom home page, which shares no markup
/// with the stock Madara one.
fn parse_home(html: &Document, params: &Params) -> HomeLayout {
	let cards = |selector: &str| -> Vec<Manga> {
		html.select(selector)
			.map(|els| els.filter_map(|el| parse_card(&el)).collect())
			.unwrap_or_default()
	};
	let scroller = |title: &str, entries: Vec<Manga>| HomeComponent {
		title: Some(title.into()),
		subtitle: None,
		value: HomeComponentValue::Scroller {
			entries: entries.into_iter().map(|m| m.into()).collect(),
			listing: None,
		},
	};

	let mut components = Vec::new();
	let popular = cards("#popRank a.rcard");
	if !popular.is_empty() {
		components.push(scroller("Popular today", popular));
	}
	let latest: Vec<MangaWithChapter> = html
		.select("#latestWrap .gcard-w")
		.map(|els| els.filter_map(|el| parse_latest(&el, params)).collect())
		.unwrap_or_default();
	if !latest.is_empty() {
		components.push(HomeComponent {
			title: Some("Latest updates".into()),
			subtitle: None,
			value: HomeComponentValue::MangaChapterList {
				page_size: Some(4),
				entries: latest,
				listing: None,
			},
		});
	}
	let new = cards("#freshRow a.fcard");
	if !new.is_empty() {
		components.push(scroller("New series", new));
	}
	HomeLayout { components }
}

/// A cover card, which is a single link with the title in its `title` attribute.
fn parse_card(link: &Element) -> Option<Manga> {
	let url = link.attr("abs:href")?;
	Some(Manga {
		key: url.strip_prefix_or_self(BASE_URL).into(),
		title: link.attr("title")?,
		cover: link.select_first("img").and_then(|img| img.img_attr(false)),
		url: Some(url),
		..Default::default()
	})
}

/// A latest-updates card with its newest chapter.
fn parse_latest(el: &Element, params: &Params) -> Option<MangaWithChapter> {
	let manga = parse_card(&el.select_first("a.gcard")?)?;
	let link = el.select_first("a.gc-ch")?;
	let url = link.attr("abs:href")?;
	// own_text skips the nested "New" badge.
	let title = link.select_first(".gc-cl")?.own_text()?;
	Some(MangaWithChapter {
		manga,
		chapter: Chapter {
			key: url.strip_prefix_or_self(BASE_URL).into(),
			chapter_number: find_first_f32(&title),
			title: Some(title),
			date_uploaded: link
				.select_first(".gc-ago")
				.and_then(|el| el.text())
				.map(|date| parse_chapter_date(params, &date)),
			url: Some(url),
			..Default::default()
		},
	})
}

register_source!(
	Madara<ManhuaUS>,
	DeepLinkHandler,
	Home,
	MigrationHandler,
	ImageRequestProvider
);

#[cfg(test)]
mod test {
	use super::*;
	use aidoku::{
		Home, ImageRequestProvider, MangaStatus, MigrationHandler, PageContent, alloc::vec,
	};
	use aidoku_test::aidoku_test;

	#[aidoku_test]
	fn slugify_test() {
		assert_eq!(slugify("I’m An Evil God"), "im-an-evil-god");
		assert_eq!(slugify("Re:Zero - Part 2!"), "re-zero-part-2");
	}

	#[aidoku_test]
	fn migration_test() {
		let source = Madara::<ManhuaUS>::new();
		let manga = source
			.handle_manga_migration("/manga/magic-emperor/".into())
			.expect("series not matched");
		assert_ne!(manga, "/manga/magic-emperor/");
		// A bare slug is the legacy form of the same key.
		assert_eq!(
			source
				.handle_manga_migration("magic-emperor".into())
				.unwrap(),
			manga
		);
		let chapter = source
			.handle_chapter_migration(
				"/manga/magic-emperor/".into(),
				"/manga/magic-emperor/chapter-5/".into(),
			)
			.unwrap();
		assert_eq!(chapter, format!("{manga}chapter-5/"));

		// The migrated keys must be ones the site really lists.
		let update = source
			.get_manga_update(
				Manga {
					key: manga,
					..Default::default()
				},
				true,
				true,
			)
			.expect("migrated series failed to load");
		assert_eq!(update.title, "Magic Emperor");
		assert!(update.chapters.unwrap().iter().any(|c| c.key == chapter));

		// Unknown series fail so the app keeps the old key.
		assert!(
			source
				.handle_manga_migration("/manga/not-a-real-series-xyz/".into())
				.is_err()
		);
	}

	/// The site's search doesn't match "wolfs" to "Wolf's", so these titles need the
	/// trimmed search. The last one is over the nine-word search limit.
	#[aidoku_test]
	fn hard_title_migration_test() {
		let source = Madara::<ManhuaUS>::new();
		for slug in [
			"the-wolfs-forest",
			"the-heros-ballad",
			"online-game-divine-knight-is-destroying-stars-with-your-bare-hands-really-that-hard",
		] {
			assert!(
				source.handle_manga_migration(slug.into()).is_ok(),
				"{slug} not matched"
			);
		}
	}

	#[aidoku_test]
	fn missing_series_test() {
		let manga = Manga {
			key: "/manga/not-a-real-series-xyz/".into(),
			..Default::default()
		};
		assert!(
			Madara::<ManhuaUS>::new()
				.get_manga_update(manga, true, true)
				.is_err()
		);
	}

	#[aidoku_test]
	fn home_test() {
		let home = Madara::<ManhuaUS>::new().get_home().expect("home failed");
		assert_eq!(home.components.len(), 3);
	}

	/// Go from browse to a page, then fetch a cover and a page the way the app does.
	#[aidoku_test]
	fn browse_details_pages_test() {
		let source = Madara::<ManhuaUS>::new();
		let results = source
			.get_search_manga_list(None, 1, vec![])
			.expect("browse failed");
		assert!(results.has_next_page, "no second page");
		let entry = results
			.entries
			.into_iter()
			.next()
			.expect("browse was empty");
		let cover = entry.cover.clone().expect("no cover listed");

		let manga = source
			.get_manga_update(entry, true, true)
			.expect("manga update failed");
		assert!(manga.cover.is_some(), "no cover");
		assert!(manga.description.is_some(), "no description");
		assert!(
			manga.tags.as_ref().is_some_and(|t| !t.is_empty()),
			"no tags"
		);
		assert_ne!(manga.status, MangaStatus::Unknown);
		let chapter = manga
			.chapters
			.clone()
			.expect("no chapters")
			.into_iter()
			.next_back()
			.expect("no chapters listed");
		assert!(chapter.chapter_number.is_some(), "no chapter number");
		let pages = source.get_page_list(manga, chapter).expect("pages failed");
		let PageContent::Url(page_url, context) = &pages.first().expect("no pages").content else {
			panic!("page is not a url");
		};

		for (url, context) in [(cover, None), (page_url.clone(), context.clone())] {
			let response = source
				.get_image_request(url.clone(), context)
				.expect("image request failed")
				.send()
				.expect("image fetch failed");
			assert_eq!(response.status_code(), 200, "{url}");
		}
	}
}
