use jsonschema::Validator;
use lru::LruCache;
use once_cell::sync::Lazy;
use pgrx::{prelude::*, GucSetting, JsonB};
use serde_json::Value;
use std::num::NonZeroUsize;
use std::sync::Mutex;

static CACHE_SIZE_GUC: GucSetting<i32> = GucSetting::<i32>::new(100);

pgrx::pg_module_magic!(name, version);

/*
 * Global cache for compiled JSON Schemas.
 * PostgreSQL backends are single-threaded processes, but Mutex is required for
 * Send/Sync compatibility with Lazy. The LRU cache prevents memory exhaustion. 
*/
static SCHEMA_CACHE: Lazy<Mutex<LruCache<Value, Validator>>> = Lazy::new(|| {
    Mutex::new(LruCache::new(
        NonZeroUsize::new(100).expect("Invalid cache size"),
    ))
});

/*
 * #[pg_guard] ensures that if a Postgres error occurs, Rust can 
 * safely clean up its stack frames before Postgres "jumps" away.
 *
 * extern "C-unwind" tells the compiler that it is safe for 
 * Postgres exceptions (setjmp/longjmp) to pass through this function.
 * Without this, a Postgres error would trigger an immediate 
 * "Abort" of the entire database process.
 * 
 * GUC PARAMETER DEFINITIONS:
 * 1. Name (c""): The SQL string used to SET or SHOW this variable. 
 * 2. Short Description: A one-line summary for the pg_settings system view.
 * 3. Long Description: Detailed documentation for administrators.
 * 4. Value Reference: A pointer to the static GucSetting<i32> that holds the state.
 * 5. Min Value (1): Prevents the cache from being set to 0, avoiding logical errors.
 * 6. Max Value (1000): Caps memory usage to prevent per-backend OOM (Out Of Memory).
 * 7. Context (Suset): Superuser Set; allows runtime changes by admins without a restart.
 * 8. Flags (default): Standard behavior for visibility and reporting.
 *
 */
#[pg_guard]
pub unsafe extern "C-unwind" fn _PG_init() {
    pgrx::guc::GucRegistry::define_int_guc(
        c"json_validator.cache_size",
        c"Max number of compiled schemas to keep in memory.",
        c"Valid values are between 1 and 1000.",
        &CACHE_SIZE_GUC,
        1,
        1000,
        pgrx::guc::GucContext::Suset,
        pgrx::guc::GucFlags::default(),
    );
}

/*
* Internal helper to validate a JSON instance against a schema.
* This function handles the "hot path" of the extension and manages the LRU cache.
*/
fn perform_validation(schema_val: Value, instance_val: &Value) -> bool {
    let mut cache = SCHEMA_CACHE.lock().unwrap();
    
    let target_size = CACHE_SIZE_GUC.get() as usize;

    if cache.cap().get() != target_size {
        if let Some(new_cap) = NonZeroUsize::new(target_size) {
            cache.resize(new_cap);
        }
    }

    // Check if validator is already compiled in cache
    if let Some(validator) = cache.get(&schema_val) {
        return validator.is_valid(instance_val);
    }

    // Otherwise, compile it
    match jsonschema::validator_for(&schema_val) {
        Ok(validator) => {
            cache.put(schema_val.clone(), validator);
            // Get it back to validate
            cache.get(&schema_val).unwrap().is_valid(instance_val)
        }
        Err(_) => false,
    }
}

/*
* Standard SQL function: validate_json_schema(schema, instance)
* Maps directly to the 'immutable' and 'parallel_safe' Postgres function.
*/
#[pg_extern(immutable, parallel_safe)]
fn validate_json_schema(schema: JsonB, instance: JsonB) -> bool {
    perform_validation(schema.0, &instance.0)
}

/*
* Custom Operator: instance @@ schema
* Using #[pg_operator] tells pgrx to generate the SQL 'CREATE OPERATOR' script.
*/
#[pg_operator(immutable, parallel_safe)]
#[opname(@@)]
fn jsonb_matches_schema_op(instance: JsonB, schema: JsonB) -> bool {
    perform_validation(schema.0, &instance.0)
}

/*
* Returns a list of human-readable error messages if validation fails.
* Useful for debugging why a CHECK constraint or a query returned 'false'.
*/
#[pg_extern(immutable, parallel_safe)]
fn explain_json_schema_errors(schema: JsonB, instance: JsonB) -> Vec<String> {
    let s = &schema.0;
    let i = &instance.0;

    match jsonschema::validator_for(s) {
        Ok(validator) => validator
            .iter_errors(i)
            .map(|error| format!("At {}: {}", error.instance_path(), error))
            .collect(),
        Err(e) => vec![format!("Invalid Schema Definition: {}", e)],
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use pgrx::prelude::*;

    // Test the Boolean Operator (@@)
    #[pg_test]
    fn test_operator_valid() {
        let result = Spi::get_one::<bool>(
            "SELECT '{\"name\": \"Gemini\"}'::jsonb @@ '{\"required\": [\"name\"]}'::jsonb"
        );
        assert_eq!(result, Ok(Some(true)));
    }

    // Test if the operator is invalid
    #[pg_test]
    fn test_operator_invalid() {
        let result = Spi::get_one::<bool>(
            "SELECT '{\"age\": 30}'::jsonb @@ '{\"required\": [\"name\"]}'::jsonb"
        );
        assert_eq!(result, Ok(Some(false)));
    }

    // Test the Standard Function (validate_json_schema)
    #[pg_test]
    fn test_function_call() {
        let result = Spi::get_one::<bool>(
            "SELECT validate_json_schema('{\"type\": \"array\"}'::jsonb, '[1, 2, 3]'::jsonb)"
        );
        assert_eq!(result, Ok(Some(true)));
    }

    // Test the Diagnostic Function (explain_json_schema_errors)
    #[pg_test]
    fn test_explanation_logic() {
        let errors = Spi::connect(|client| {
            let mut cursor = client.select(
                "SELECT unnest(explain_json_schema_errors('{\"properties\": {\"age\": {\"type\": \"integer\"}}}'::jsonb, '{\"age\": \"thirty\"}'::jsonb))",
                None,
                &[],
            )?;
            
            let mut results = Vec::new();
            while let Some(row) = cursor.next() {
                results.push(row.get::<String>(1).unwrap().unwrap());
            }
            Ok::<Vec<String>, spi::Error>(results)
        }).unwrap();

        assert!(!errors.is_empty());
        assert!(errors[0].contains("is not of type \"integer\""));
    }

    // Test GUC Integration & Cache Persistence
    #[pg_test]
    fn test_guc_interaction() {
        // Change the GUC value in the current session
        Spi::run("SET json_validator.cache_size = 10;").expect("Failed to set GUC");
        
        // FETCH AS STRING: "SHOW" returns text, so we get it as a String first
        let val_str = Spi::get_one::<String>("SHOW json_validator.cache_size")
            .expect("SPI query failed")
            .expect("GUC not found");
        
        // Parse the string to an i32 for the assertion
        let val_int: i32 = val_str.parse().expect("Failed to parse GUC text to int");
        
        assert_eq!(val_int, 10);
        
        // Ensure validation still works (triggers the internal cache resize)
        let result = Spi::get_one::<bool>("SELECT '1'::jsonb @@ '{\"type\": \"integer\"}'::jsonb");
        assert_eq!(result, Ok(Some(true)));
    }
}

#[cfg(any(test, feature = "pg_test"))]
pub mod pg_test {
    pub fn setup(_options: Vec<&str>) {
        // Initialization if needed
    }

    pub fn postgresql_conf_options() -> Vec<&'static str> {
        // Any specific Postgres settings for tests
        vec![]
    }
}
