<?php
/*
 * Must-use plugin: with NO_REST=1 (see compose.yml), the test blog closes
 * its REST API to visitors, like the blogs that do, so pressreel's RSS
 * fallback can be tested. Visitors then get an error on /wp-json/ and
 * /?rest_route=/; logged-in users keep the API, so the editor still works.
 */

if (getenv('NO_REST') !== '1') {
    return;
}

add_filter('rest_authentication_errors', function ($result) {
    if (!empty($result) || is_user_logged_in()) {
        return $result;
    }
    return new WP_Error('rest_disabled', 'The REST API is disabled on this site.', ['status' => 401]);
});

// Do not advertise the API in pages or headers either.
remove_action('wp_head', 'rest_output_link_wp_head');
remove_action('template_redirect', 'rest_output_link_header', 11);
