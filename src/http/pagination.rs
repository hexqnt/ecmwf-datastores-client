use std::collections::HashSet;

use reqwest::Method;
use serde::{Deserialize, de::DeserializeOwned};
use url::Url;

use crate::error::{Error, Result};

use super::{HttpClient, RequestTemplate, TypedResponse};

const MAX_AUTO_PAGES: usize = 10_000;

#[derive(Debug, Clone)]
pub struct Paged<T> {
    url: Url,

    http: HttpClient,

    items: Vec<T>,

    links: Vec<PageLink>,
}

impl<T: Send + Sync> Paged<T> {
    pub(crate) fn new(items: Vec<T>, links: Vec<PageLink>, url: Url, http: HttpClient) -> Self {
        Self {
            url,
            http,
            items,
            links,
        }
    }

    pub(crate) fn http(&self) -> &HttpClient {
        &self.http
    }

    pub(crate) fn items(&self) -> &[T] {
        &self.items
    }

    pub(crate) fn into_items(self) -> Vec<T> {
        self.items
    }

    pub(crate) fn link_href_optional(&self, rel: &str) -> Result<Option<Url>> {
        resolve_link(
            &self.url,
            rel,
            self.links
                .iter()
                .map(|link| (link.rel.as_deref(), link.href.as_deref())),
        )
    }

    pub(crate) async fn fetch<P: DeserializeOwned + Send>(
        &self,
        rel: &str,
    ) -> Result<Option<TypedResponse<P>>> {
        let Some(url) = self.link_href_optional(rel)? else {
            return Ok(None);
        };
        let template = RequestTemplate::new(Method::GET, url);
        self.http.execute_typed_response(&template).await.map(Some)
    }

    pub(crate) async fn follow<P>(&self, rel: &str) -> Result<Option<Self>>
    where
        P: PagePayload<T> + Send,
    {
        let Some(response) = self.fetch::<P>(rel).await? else {
            return Ok(None);
        };
        let (items, links) = response.body.into_page();
        Ok(Some(Self::new(
            items,
            links,
            response.url,
            self.http.clone(),
        )))
    }

    pub(crate) async fn collect_all<P>(self) -> Result<Vec<T>>
    where
        P: PagePayload<T> + Send,
    {
        let mut page = self;
        let mut items = std::mem::take(&mut page.items);
        let mut visited = HashSet::new();
        loop {
            visited.insert(page.url.clone());
            items.append(&mut page.items);
            let Some(next_url) = page.link_href_optional("next")? else {
                return Ok(items);
            };
            if visited.contains(&next_url) {
                return Err(Error::InvalidResponse(
                    "pagination link cycle detected".into(),
                ));
            }
            if visited.len() >= MAX_AUTO_PAGES {
                return Err(Error::InvalidResponse(format!(
                    "pagination exceeded {MAX_AUTO_PAGES} pages"
                )));
            }
            let response = page
                .http
                .execute_typed_response::<P>(&RequestTemplate::new(Method::GET, next_url))
                .await?;
            let (next_items, links) = response.body.into_page();
            page = Self::new(next_items, links, response.url, page.http);
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PageLink {
    rel: Option<String>,

    href: Option<String>,
}

pub trait PagePayload<T>: DeserializeOwned {
    fn into_page(self) -> (Vec<T>, Vec<PageLink>);
}

/// Resolves a unique relation while retaining errors for malformed matching links.
pub fn resolve_link<'a>(
    base: &Url,
    rel: &str,
    links: impl IntoIterator<Item = (Option<&'a str>, Option<&'a str>)>,
) -> Result<Option<Url>> {
    let mut matches = links
        .into_iter()
        .filter(|(relation, _)| *relation == Some(rel));
    let Some((_, href)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(Error::link(rel));
    }
    let href = href.ok_or_else(|| Error::link(rel))?;
    Ok(Some(base.join(href).or_else(|_| Url::parse(href))?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_only_unique_matching_links() {
        let base = Url::parse("https://example.test/jobs/job-1?request=true").unwrap();
        let links = [(Some("results"), Some("./result")), (Some("other"), None)];
        assert_eq!(
            resolve_link(&base, "results", links)
                .unwrap()
                .unwrap()
                .as_str(),
            "https://example.test/jobs/result"
        );
        assert!(resolve_link(&base, "next", links).unwrap().is_none());
        for links in [
            [(Some("next"), None), (Some("other"), Some("?page=1"))],
            [
                (Some("next"), Some("?page=1")),
                (Some("next"), Some("?page=2")),
            ],
        ] {
            assert!(
                matches!(resolve_link(&base, "next", links), Err(Error::Link { rel }) if rel == "next")
            );
        }
    }
}
