//! What the Komga migration ([migrator.rs](migrator.rs)) and the source import ([source_import.rs](source_import.rs))
//! both create when the server lacks it: a tag, a person or a person role from a name. Whether one is missing is each
//! run's own matching; these only create. `None` is what the server already has under that name, which is not a
//! failure.

use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::person::{PersonCreateDto, PersonDto};
use manax_library::dto::person_role::PersonRoleCreateDto;
use manax_library::dto::tag::TagCreateDto;

use crate::komga::name_parts;
use crate::migrator::random_color;

/// The id of the tag created with a random colour, `None` if the server has it.
pub async fn create_tag(api: &ManaxApi, name: &str) -> Result<Option<i64>, ApiError> {
    let tag = TagCreateDto {
        name: name.to_owned(),
        color_argb: random_color(),
    };
    absent(api.create_tag(&tag).await, ErrorCode::TagAlreadyExists)
}

/// The person created from a full name (see `name_parts`), `None` if the server has it.
pub async fn create_person(api: &ManaxApi, name: &str) -> Result<Option<PersonDto>, ApiError> {
    let (first_name, last_name, pseudonym) = name_parts(name);
    let person = PersonCreateDto {
        first_name,
        last_name,
        pseudonym,
        description: String::new(),
    };
    let id = absent(api.create_person(&person).await, ErrorCode::PersonAlreadyExists)?;
    Ok(id.map(|id| PersonDto {
        id,
        first_name: person.first_name,
        last_name: person.last_name,
        pseudonym: person.pseudonym,
        description: String::new(),
        serie_ids: Vec::new(),
        series: Vec::new(),
    }))
}

/// The id of the person role created, `None` if the server has it.
pub async fn create_role(api: &ManaxApi, name: &str) -> Result<Option<i64>, ApiError> {
    let role = PersonRoleCreateDto { name: name.to_owned() };
    absent(api.create_person_role(&role).await, ErrorCode::PersonRoleAlreadyExists)
}

fn absent(result: Result<i64, ApiError>, already_exists: ErrorCode) -> Result<Option<i64>, ApiError> {
    match result {
        Ok(id) => Ok(Some(id)),
        Err(error) if error.code() == Some(already_exists) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use serde_json::json;

    use super::*;
    use crate::test_server::{Stub, ok, refused};

    fn wait<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Runtime::new().unwrap().block_on(future)
    }

    /// A server that creates everything as 7, or refuses everything with `refusal`.
    fn server(refusal: Option<ErrorCode>) -> (Stub, ManaxApi) {
        let stub = Stub::start(move |request| match (request.path.as_str(), refusal) {
            ("/api/auth/login", _) => ok(json!({
                "accessToken": "access", "refreshToken": "refresh",
                "user": {"id": 1, "username": "owner", "role": 3, "ageRatingId": 1, "creation": "2024-01-01T00:00:00Z"}
            })),
            (_, Some(code)) => refused(code),
            (_, None) => ok(json!(7)),
        });
        let api = ManaxApi::new(&stub.address).unwrap();
        wait(api.login("owner", "password")).unwrap();
        (stub, api)
    }

    #[test]
    fn created_ones_give_their_id() {
        let (stub, api) = server(None);
        assert_eq!(wait(create_tag(&api, "Action")).unwrap(), Some(7));
        assert_eq!(wait(create_role(&api, "Writer")).unwrap(), Some(7));
        let person = wait(create_person(&api, "Eiichiro Oda")).unwrap().unwrap();
        assert_eq!(person.id, 7);
        assert_eq!(
            (person.first_name.as_str(), person.last_name.as_str()),
            ("Eiichiro", "Oda")
        );
        assert!(person.pseudonym.is_empty());
        let tag = stub.requests("POST", "/api/tags")[0].json();
        assert_eq!(tag["name"], "Action");
        assert_eq!((tag["colorArgb"].as_i64().unwrap() as u32) >> 24, 0xFF);
    }

    #[test]
    fn a_name_of_three_words_is_a_pseudonym() {
        let (_, api) = server(None);
        let person = wait(create_person(&api, "Team Ni Ichi")).unwrap().unwrap();
        assert_eq!(person.pseudonym, "Team Ni Ichi");
        assert!(person.first_name.is_empty() && person.last_name.is_empty());
    }

    #[test]
    fn what_the_server_has_is_none() {
        let (_, api) = server(Some(ErrorCode::TagAlreadyExists));
        assert_eq!(wait(create_tag(&api, "Action")).unwrap(), None);
        let (_, api) = server(Some(ErrorCode::PersonRoleAlreadyExists));
        assert_eq!(wait(create_role(&api, "Writer")).unwrap(), None);
        let (_, api) = server(Some(ErrorCode::PersonAlreadyExists));
        assert!(wait(create_person(&api, "Eiichiro Oda")).unwrap().is_none());
    }

    #[test]
    fn any_other_refusal_is_an_error() {
        let (_, api) = server(Some(ErrorCode::TagAlreadyExists));
        assert!(wait(create_role(&api, "Writer")).is_err());
    }
}
