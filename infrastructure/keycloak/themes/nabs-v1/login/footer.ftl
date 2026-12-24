<#-- NABS: fills keycloak.v2's empty footer hook with the installation's own text (the description
     of the Workspace's client, set in the administration) and a link to the documentation. -->
<#macro content>
    <#if (client.description)?has_content>
        <p class="nabs-sign-in-text">${client.description}</p>
    </#if>
    <p class="nabs-footer"><a href="https://notbs.org/docs/" target="_blank" rel="noopener noreferrer">${msg("nabsDocumentation")}</a></p>
</#macro>
